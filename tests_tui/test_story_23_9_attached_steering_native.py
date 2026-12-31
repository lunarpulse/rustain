"""23-9 (row 9r): `/steer <text>` in the ATTACHED rich writer, real daemon, real binaries, 80x24.

A real `rustain daemon start --foreground` plus separate real `rustain daemon attach` rich TUI
processes (each in its own PTY at 80x24), a loopback Anthropic-wire stub that records every
request, isolated HOME/data, an operator config directory under the runner's home that holds a
config.toml (D-106/D-107), no paid API. The provider's first answer is a `Glob` tool call (a
read-only built-in the daemon runs without approval) held at a stub barrier, so the turn is
deterministically live until the test releases it; no ordering below depends on a sleep.

Proven here:
  * a steer typed in the attached writer shows `Steering queued` before anything is delivered,
    then joins the SAME turn's next provider request exactly once, as a user text block after the
    tool result, with `Steering sent`; the next ordinary message starts a distinct turn whose
    request carries it zero times;
  * a second, read-only rich attach (the daemon grants it read-only because the writer is held)
    shows `Steering needs this writable tab` and issues no request of its own;
  * a successor writer that attaches after the first writer left, while that writer's turn still
    runs, is shown the live turn and is refused (`the running turn did not start at this
    terminal`) with no provider effect;
  * the text reaches the provider request and nowhere else: after the daemon stops, a sweep of
    the daemon's captured output, the runtime logs (`RUST_LOG=debug`), the trace export, the
    whole data root (session store), the workspace and the home finds the steering text nowhere,
    while the positive control shows the provider request carried it.
The lane (`native_nightly`) is assigned by tests_tui/lanes.json, not by a marker in this file.
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import tempfile
import threading
import time
import traceback
from urllib.parse import urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import harness

import test_story_23_8_trace_capture as base
from test_story_6_0a_cancellation import _ready

STEER = "T239-NATIVE-STEER-SENTINEL-4e8c"
READ_ONLY_TEXT = "T239-NATIVE-READONLY-SENTINEL-19ab"
ORPHAN = "T239-NATIVE-ORPHAN-SENTINEL-c07d"
DONE = "T239-NATIVE-DONE"
AFTER = "T239-NATIVE-AFTER"
ORPHAN_DONE = "T239-NATIVE-ORPHAN-DONE"
GO = "t239 go"
ORDINARY = "t239 ordinary"
QUEUED_NOTICE = "Steering queued"
SENT_NOTICE = "Steering sent"
READ_ONLY_REFUSAL = "Steering needs this writable tab"
WRONG_ORIGIN_REFUSAL = "the running turn did not start at this terminal"
HOLD_SECONDS = 90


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


class _Stub:
    """Loopback Anthropic server answering tool-carrying requests from an ordered script.

    A step is `("tool", tool_id, held)`, `("call", (tool_id, name, input), held)` or
    `("text", reply, held)`. A held step sends the response
    head, sets `entered`, and writes nothing more until `release` is set.
    """

    def __init__(self, stack, steps, models=False):
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.steps = list(steps)
        self.requests = []  # raw JSON text of every model request with tools, in arrival order
        self.every = []  # raw JSON text of every POST body (tools or not)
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
                    listed = (b'{"data":[{"id":"claude-sonnet-4-6","type":"model","display_name":"stub"}],'
                              b'"has_more":false}' if models else b'{"data":[],"has_more":false}')
                    self.respond(b"{}" if path == "/api.json" else listed)
                except Exception:
                    owner.errors.put(traceback.format_exc())
                    self.close_connection = True

            def do_POST(self):
                try:
                    assert urlsplit(self.path).path == "/v1/messages", self.path
                    raw = self.rfile.read(int(self.headers["Content-Length"]))
                    body = json.loads(raw)
                    with owner.lock:
                        owner.every.append(raw.decode("utf-8"))
                    if "stream" not in body and body.get("max_tokens") == 1:
                        self.respond(b'{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],'
                                     b'"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}')
                        return
                    if not body.get("tools"):
                        head, tail, step = base._start_text("T239 aux"), base._finish(), None
                    else:
                        with owner.lock:
                            step = len(owner.requests)
                            owner.requests.append(raw.decode("utf-8"))
                        assert step < len(owner.steps), f"unscripted model request #{step}"
                        kind, value, _held = owner.steps[step]
                        if kind == "tool":
                            head, tail = _tool_stream(value, "Glob", {"pattern": "*.txt"}), b""
                        elif kind == "call":
                            # Story 26.11: a tool call of the script's own choosing.
                            head, tail = _tool_stream(*value), b""
                        else:
                            head, tail = base._start_text(value + "\n"), base._finish()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    held = step is not None and owner.steps[step][2]
                    if held:
                        self.wfile.flush()
                        owner.entered[step].set()
                        assert owner.release[step].wait(HOLD_SECONDS), f"step {step} was never released"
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

    def count(self, needle):
        """How many times `needle` occurs in each tool-carrying request, in order."""
        with self.lock:
            return [raw.count(needle) for raw in self.requests]

    def count_everywhere(self, needle):
        with self.lock:
            return sum(raw.count(needle) for raw in self.every)

    def request(self, index):
        with self.lock:
            return json.loads(self.requests[index])

    def wait_entered(self, tui, index, label):
        deadline = time.monotonic() + 60
        while not self.entered[index].is_set():
            tui.get_screen_text()
            self.check()
            assert time.monotonic() < deadline, f"stub never reached {label}"


class _World:
    def __init__(self, monkeypatch, stack, root, steps, models=False):
        monkeypatch.setattr(harness, "TERM_COLS", 80)
        monkeypatch.setattr(harness, "TERM_ROWS", 24)
        self.stack = stack
        self.workspace, home = root / "workspace", root / "home"
        self.workspace.mkdir()
        home.mkdir()
        (self.workspace / ".rustain").mkdir()
        (self.workspace / ".env").write_text("")
        (self.workspace / "a-file.txt").write_text("x")
        self.home = home
        self.data = Path(tempfile.mkdtemp(prefix=".r239-tui-", dir=harness.PROTECTED_DATA_PARENT))
        stack.callback(lambda: __import__("shutil").rmtree(self.data, ignore_errors=True))
        self.binary = harness._resolve_binary()[0].resolve()
        assert self.binary.is_file(), f"RUSTAIN_TUI_BINARY does not name a file: {self.binary}"
        self.stub = _Stub(stack, steps, models=models)
        safe = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL") if name in os.environ}
        monkeypatch.setattr(harness, "_load_env", lambda: dict(safe))
        monkeypatch.setattr(harness, "ENV_FILE", root / "no-dotenv-file")
        self.log_dir = root / "logs"
        self.log_dir.mkdir()
        self.env = {
            **safe,
            "HOME": str(home), "XDG_CONFIG_HOME": str(home / "xdg-config"),
            "XDG_DATA_HOME": str(home / "xdg-data"), "XDG_CACHE_HOME": str(home / "xdg-cache"),
            "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(self.workspace / ".rustain"),
            "RUSTAIN_DATA_DIR": str(self.data), "RUSTAIN_LOG_PATH": str(self.log_dir / "runtime.log"),
            "RUST_LOG": "debug", "ANTHROPIC_API_KEY": "sk-ant-23-9-loopback-key-canary",
            "ANTHROPIC_AUTH_TOKEN": "", "ANTHROPIC_BASE_URL": self.stub.origin,
            "RUSTAIN_MODELS_DEV_URL": self.stub.origin, "NO_PROXY": "*", "no_proxy": "*",
            "TERM": "xterm-256color",
        }
        self.daemon_out = self.log_dir / "daemon.out"
        out = stack.enter_context(self.daemon_out.open("w"))
        self.daemon = subprocess.Popen(
            [str(self.binary), "--record-local-traces", "daemon", "start", "--foreground"],
            cwd=self.workspace, env=self.env, stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
        stack.callback(self.stop_daemon)
        deadline = time.monotonic() + 60
        while True:
            assert self.daemon.poll() is None, self.daemon_out.read_text()
            status = subprocess.run([str(self.binary), "daemon", "status"], cwd=self.workspace, env=self.env,
                                    capture_output=True, text=True, timeout=10)
            if status.returncode == 0 and "running" in (status.stdout + status.stderr).lower():
                break
            assert time.monotonic() < deadline, self.daemon_out.read_text() + status.stdout + status.stderr
            time.sleep(0.2)

    def attach(self, tag):
        tui = base._Tui(binary=self.binary, build=False, fresh=False, workspace=self.workspace,
                        allowed_tools=["Glob"], env_overrides=dict(self.env), extra_args=["daemon", "attach"])
        tui.check_server = self.stub.check
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        base._wait(tui, lambda s: _ready(s) or "read-only" in s.lower() or "Read-only" in s, f"{tag} attached")
        return tui

    def stop_daemon(self):
        if self.daemon.poll() is None:
            try:
                os.killpg(self.daemon.pid, signal.SIGTERM)
                self.daemon.wait(timeout=30)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                try:
                    os.killpg(self.daemon.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def stop_daemon_and_sweep(self, needles, extra_outputs=()):
        """Stop the daemon, then require none of `needles` anywhere it or the clients wrote."""
        subprocess.run([str(self.binary), "daemon", "stop"], cwd=self.workspace, env=self.env,
                       capture_output=True, text=True, timeout=60)
        try:
            self.daemon.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.stop_daemon()
        searched, found, saw_session, saw_trace, saw_log = 0, [], False, False, False
        for root in (self.data, self.workspace, self.home, self.log_dir):
            for path in root.rglob("*"):
                if path.is_symlink() or not path.is_file():
                    continue
                try:
                    data = path.read_bytes()
                except OSError:
                    continue
                searched += 1
                saw_session = saw_session or GO.encode() in data
                saw_trace = saw_trace or ("traces" in path.parts)
                saw_log = saw_log or (path.name.startswith("runtime.log") and bool(data))
                for needle in needles:
                    if needle.encode() in data:
                        found.append((needle, str(path)))
        for text in extra_outputs:
            searched += 1
            found.extend((needle, "process output") for needle in needles if needle in text)
        assert not found, f"the steering text leaked: {found}"
        assert saw_session and saw_trace and saw_log, (saw_session, saw_trace, saw_log)
        assert searched > 10, searched


def _type_command(tui, line):
    tui.send(line)
    base._wait(tui, lambda screen: line in screen, f"typed {line!r}")
    tui.send("\r")


def _assert_body_free(screen, token):
    for row in screen.split("\n"):
        if "Steering" in row or "steer" in row.lower():
            assert token not in row, f"steering text leaked into a notice row:\n{row}"


def _tail_blocks(raw):
    body = json.loads(raw)
    content = body["messages"][-1]["content"]
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    return body["messages"][-1]["role"], content


def test_attached_writer_steers_the_same_turn_once_and_readonly_cannot_steer(monkeypatch):
    steps = [("tool", "toolu_t239_a", True), ("text", DONE, False), ("text", AFTER, False)]
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r239-tui-")))
        world = _World(monkeypatch, stack, root, steps)
        writer = world.attach("writer")
        reader = world.attach("reader")
        assert "read-only" in reader.get_screen_text().lower(), reader.get_screen_text()
        assert "read-only" not in writer.get_screen_text().lower(), writer.get_screen_text()

        base._submit(writer, GO)
        world.stub.wait_entered(writer, 0, "the held tool-call response")

        # Queued first: nothing has been delivered, and the notice never carries the text.
        _type_command(writer, f"/steer {STEER}")
        screen = base._wait(writer, lambda s: QUEUED_NOTICE in s, "the queued notice")
        _assert_body_free(screen, STEER)
        assert world.stub.count(STEER) == [0], "queued is not delivered"

        # A read-only attachment cannot steer: refused locally, no request, no leak.
        _type_command(reader, f"/steer {READ_ONLY_TEXT}")
        screen = base._wait(reader, lambda s: READ_ONLY_REFUSAL in s, "the read-only refusal")
        _assert_body_free(screen, READ_ONLY_TEXT)

        world.stub.release[0].set()
        base._wait(writer, lambda s: SENT_NOTICE in s or DONE in s, "the admitted notice or the reply")
        base._wait(writer, lambda s: DONE in s and _ready(s), "the steered continuation reply")
        world.stub.check()
        assert world.stub.count(STEER) == [0, 1], "the continuation carries it exactly once"
        role, blocks = _tail_blocks(world.stub.requests[1])
        assert role == "user" and blocks[0]["type"] == "tool_result", blocks
        assert any(b["type"] == "text" and STEER in b["text"] for b in blocks[1:]), blocks
        assert len(world.stub.requests) == 2, "the steer made no request of its own"

        # An ordinary message is a distinct, later turn that carries it zero times.
        base._submit(writer, ORDINARY)
        base._wait(writer, lambda s: AFTER in s and _ready(s), "the ordinary turn")
        assert world.stub.count(STEER) == [0, 1, 0]
        assert world.stub.count(READ_ONLY_TEXT) == [0, 0, 0]
        assert world.stub.count_everywhere(READ_ONLY_TEXT) == 0
        # The text never reached a tool-free (auxiliary or probe) request either.
        assert world.stub.count_everywhere(STEER) == 1

        world.stop_daemon_and_sweep([STEER, READ_ONLY_TEXT])


def test_successor_writer_is_refused_a_turn_it_did_not_start(monkeypatch):
    steps = [("tool", "toolu_t239_o", True), ("text", ORPHAN_DONE, False)]
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r239-tui-")))
        world = _World(monkeypatch, stack, root, steps)
        first = world.attach("first writer")
        base._submit(first, GO)
        world.stub.wait_entered(first, 0, "the held tool-call response")
        # The first writer leaves while its turn is still running.
        first.stop()

        # The daemon frees the writer slot asynchronously: the successor attaches as writer.
        deadline = time.monotonic() + 60
        while True:
            second = world.attach("successor")
            if "read-only" not in second.get_screen_text().lower():
                break
            second.stop()
            assert time.monotonic() < deadline, "no successor writer was granted"
            time.sleep(0.3)
        base._wait(second, lambda s: "t239 go" in s or "Working" in s or not _ready(s), "the live turn projected")
        _type_command(second, f"/steer {ORPHAN}")
        screen = base._wait(second, lambda s: WRONG_ORIGIN_REFUSAL in s, "the wrong-origin refusal")
        _assert_body_free(screen, ORPHAN)
        assert world.stub.count(ORPHAN) == [0], "no provider effect"

        world.stub.release[0].set()
        base._wait(second, lambda s: ORPHAN_DONE in s, "the orphaned turn's reply")
        world.stub.check()
        assert world.stub.count(ORPHAN) == [0, 0], "nothing was queued anywhere"
        assert world.stub.count_everywhere(ORPHAN) == 0

        world.stop_daemon_and_sweep([ORPHAN])
