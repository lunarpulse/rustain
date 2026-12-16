"""23-8 W1 (TUI leg): `rustain --record-local-traces` records provider spans for direct
typed and queued input only, and records nothing without the flag.

Real `RUSTAIN_TUI_BINARY` through the pexpect harness at 80x24, a benign loopback
Anthropic-wire stub, isolated HOME/config/data. Assertions read the files the binary wrote
(`<data>/traces/<session-id>.jsonl`, `<data>/usage/<session-id>.jsonl`), never UI wording:
screens are waited on only for the stub's own canned reply text.

Enabled run: one typed prompt is held at a stub barrier (stream open, no terminal); a second
prompt is typed and entered while it streams, so it is queued. No span exists while the first
call is held. After release both turns finish and the trace file holds exactly two
`ProviderSpan` rows (AC5 shape) whose intervals bracket the barrier hold and are sequential.
Control: the same typed prompt without the flag completes (its usage row proves it was
admitted) and no trace path exists anywhere under the data root or the workspace.

Plan approval: a typed prompt makes the stub propose a plan (direct request + its tool-result
continuation, two spans/usage rows). Only after the real `y` approval does the runtime submit the
generated execution request: it is admitted and gets its own usage row but no span, with nothing
sent before approval.

Model fallback: an agent file pins a model the loopback rejects. The typed prompt is direct
input, so its rejected call may record its own `provider_error` span. The runtime then
re-submits the same text itself with the agent's model cleared (`Patch #23` fallback arm): that
request is admitted and gets its own usage row, but it is not direct input and records no span.
Preloaded turns have no standalone TUI entry in this tree, so none is exercised here.
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import queue
import re
import socket
import shutil
import tempfile
import threading
import time
import traceback
from urllib.parse import urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import harness
import pexpect
import pytest

from fixtures.agents import write_custom_agent
from keys import DOWN, ENTER
from test_story_6_0a_cancellation import _alive, _chat_focus, _Gate, _ready
from test_story_6_2a_task_execution import _answer_decision, _hold
from test_story_6_2b_plan_cancel_native import _palette_command

KEY = "sk-ant-23-8-loopback-key-canary"
FIRST = "t238 first typed prompt"
QUEUED = "t238 second queued prompt"
CONTROL = "t238 unflagged control prompt"
HELD_PARTIAL = "T238-HELD-PARTIAL-REPLY"
QUEUED_REPLY = "T238-QUEUED-FINAL-REPLY"
CONTROL_REPLY = "T238-CONTROL-FINAL-REPLY"
SLACK_NS = 250_000_000
PLAN_PROMPT = "t238 plan proposal prompt"
PLAN_TASK = "T238-GENERATED-TASK-MARKER"
PLAN_CARD = "T238 proposed plan title"
PLAN_DONE = "T238-PLAN-TOOL-RESULT-REPLY"
GENERATED_REPLY = "T238-GENERATED-EXECUTION-REPLY"
LATER_TASK = "T238-LATER-TASK-MARKER"
AGENT_NAME = "t238-fallback-agent"
AGENT_MODEL = "t238-agent-only-model"
FALLBACK_PROMPT = "t238 fallback typed prompt"
FALLBACK_REPLY = "T238-FALLBACK-EXECUTION-REPLY"
SECOND_ERROR = "T238-2ND-ERR"
QUIT_FRAME = "System · Quit"
HEX32 = re.compile(r"[0-9a-f]{32}")
HEX16 = re.compile(r"[0-9a-f]{16}")
DECIMAL = re.compile(r"[1-9][0-9]*")
SPAN_KEYS = {"v", "name", "traceId", "spanId", "startUnixNano", "endUnixNano", "outcome"}


def _event(obj):
    return (f"event: {obj['type']}\ndata: {json.dumps(obj, separators=(',', ':'))}\n\n").encode()

# Distinct nonzero (input, output) token totals per request kind, read back from the ledger rows.
PLAN_USAGE = {"plan": (11, 13), "plan_result": (21, 23), "generated": (31, 37), "fallback": (41, 43)}



def _start_text(text, tokens_in=5):
    return b"".join(map(_event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": tokens_in}}},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
    ]))


def _finish(tokens_out=5):
    return b"".join(map(_event, [
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": tokens_out}},
        {"type": "message_stop"},
    ]))


def _bash_stream(command, usage):
    payload = json.dumps({"command": command})
    return b"".join(map(_event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": usage[0]}}},
        {"type": "content_block_start", "index": 0,
         "content_block": {"type": "tool_use", "id": "toolu_t238_bash", "name": "Bash"}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": payload}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": usage[1]}},
        {"type": "message_stop"},
    ]))


def _plan_stream(two_tasks=False):
    tasks = [{"title": PLAN_TASK, "description": "benign synthetic step"}]
    if two_tasks:
        tasks.append({"title": LATER_TASK, "description": "must never start", "depends_on": [1]})
    payload = json.dumps({"title": PLAN_CARD, "tasks": tasks})
    return b"".join(map(_event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": PLAN_USAGE["plan"][0]}}},
        {"type": "content_block_start", "index": 0,
         "content_block": {"type": "tool_use", "id": "toolu_t238_plan", "name": "propose_plan"}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": payload}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": PLAN_USAGE["plan"][1]}},
        {"type": "message_stop"},
    ]))


class _Tui(harness.RustainTUI):
    """Native spawn with PTY-driven waits and loopback handler failures surfaced."""

    def _sync_screen(self):
        self.check_server()
        try:
            data = self.child.read_nonblocking(size=65536, timeout=0.2)
        except pexpect.TIMEOUT:
            assert self.child.isalive(), "native TUI exited unexpectedly"
            return
        except pexpect.EOF:
            pytest.fail("native TUI exited before the expected screen")
        self._stream.feed(data)

    def wait_for_screen(self, text, timeout=60, poll_interval=0.5):
        _wait(self, lambda screen: text in screen, text, timeout)
        return True

    def stop(self):
        if self._child is not None:
            if self.child.isalive():
                self.child.terminate(force=True)
            self.child.close(force=True)


def _wait(tui, predicate, label, timeout=60):
    deadline = time.monotonic() + timeout
    while True:
        screen = tui.get_screen_text()
        if predicate(screen):
            return screen
        assert time.monotonic() < deadline, f"Timed out waiting for {label}:\n{screen}"


def _wait_files(tui, predicate, label, timeout=60):
    """Bounded structural wait on files, pumping the PTY so the TUI never stalls."""
    deadline = time.monotonic() + timeout
    while True:
        tui.get_screen_text()
        value = predicate()
        if value:
            return value
        assert time.monotonic() < deadline, f"Timed out waiting for {label}"


def _submit(tui, prompt):
    tui.send(prompt)
    _wait(tui, lambda screen: prompt in screen, f"typed {prompt!r}")
    tui.send("\r")


class _Stub:
    """Anthropic Messages loopback; the FIRST prompt's stream is held at a barrier."""

    def __init__(self, stack, plan=False, fallback=False):
        self.plan = plan
        self.fallback = fallback
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.main = []  # {"kind", "arrival_ns"} for every tool-bearing (turn) request
        self.release = threading.Event()
        self.held = threading.Event()
        self.release_ns = None
        self.bash_command = None  # plan == "bash": the generated task's real Bash call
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
                    body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    if "stream" not in body and body.get("max_tokens") == 1:
                        self.respond(b'{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],'
                                     b'"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}')
                        return
                    last = (body.get("messages") or [{}])[-1].get("content", "")
                    text = json.dumps(last, ensure_ascii=False)
                    model = body.get("model")
                    reject_default = owner.fallback == "reject_default" and body.get("tools")
                    # "generated_only": the pinned model serves direct work and is rejected
                    # only for the plan runtime's generated task request.
                    pinned_reject = model == AGENT_MODEL and (
                        owner.fallback != "generated_only" or "Now executing task" in text)
                    if owner.fallback and (pinned_reject or reject_default):
                        # An unknown model is a non-retryable 404 whose text names the model,
                        # which arms the runtime's fallback. In reject_default mode the default
                        # model is rejected the same way (one-shot negative control).
                        with owner.lock:
                            owner.main.append({"kind": "rejected" if model == AGENT_MODEL else "rejected_default",
                                               "arrival_ns": time.time_ns(), "model": model, "text": text})
                        # Compact JSON with the message first keeps a short marker inside the 80-column
                        # error line, so the replacement's own rejection is observable on screen.
                        marker = "" if model == AGENT_MODEL else f"{SECOND_ERROR} "
                        rejection = json.dumps({"type": "error", "error": {
                            "message": f"{marker}The model {model} does not exist",
                            "type": "not_found_error"}}, separators=(",", ":")).encode()
                        self.send_response(404)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(rejection)))
                        self.end_headers()
                        self.wfile.write(rejection)
                        return
                    if owner.plan and body.get("tools"):
                        # Classified on the LAST message only: the generated request is the
                        # synthetic "Now executing task" text; the direct work is the typed
                        # prompt and its tool-result continuation.
                        if "Now executing task" in text and PLAN_TASK in text:
                            kind, answer = "generated", GENERATED_REPLY
                        elif "Now executing task" in text:
                            kind, answer = "later", GENERATED_REPLY
                        elif PLAN_PROMPT in text:
                            kind, answer = "plan", ""
                        elif "tool_result" in text:
                            kind, answer = "plan_result", PLAN_DONE
                        else:
                            raise AssertionError(f"unexpected plan-scenario request: {text[:200]}")
                    elif not body.get("tools"):
                        kind, answer = "auxiliary", "T238 aux"
                    elif owner.fallback:
                        if FALLBACK_PROMPT not in text:
                            raise AssertionError(f"unexpected fallback-scenario request: {text[:200]}")
                        kind, answer = "fallback", FALLBACK_REPLY
                    elif FIRST in text:
                        kind, answer = "first", HELD_PARTIAL
                    elif QUEUED in text:
                        kind, answer = "queued", QUEUED_REPLY
                    elif CONTROL in text:
                        kind, answer = "control", CONTROL_REPLY
                    else:
                        raise AssertionError(f"unexpected turn request: {text[:200]}")
                    if kind != "auxiliary":
                        with owner.lock:
                            owner.main.append({"kind": kind, "arrival_ns": time.time_ns(),
                                               "model": body.get("model"), "text": text})
                    held = kind == "first"
                    tokens_in, tokens_out = (PLAN_USAGE.get(kind, (5, 5)) if owner.plan or owner.fallback
                                             else (5, 5))
                    stream = (_plan_stream(owner.plan == "bash") if kind == "plan"
                              else _bash_stream(owner.bash_command, (tokens_in, tokens_out))
                              if kind == "generated" and owner.plan == "bash"
                              else _start_text(answer, tokens_in) + (b"" if held else _finish(tokens_out)))
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    self.wfile.write(f"{len(stream):x}\r\n".encode() + stream + b"\r\n")
                    self.wfile.flush()
                    if held:
                        owner.held.set()
                        assert owner.release.wait(90), "barrier was never released"
                        tail = _finish()
                        self.wfile.write(f"{len(tail):x}\r\n".encode() + tail + b"\r\n")
                        self.wfile.flush()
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
            self.release.set()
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

    def kinds(self):
        with self.lock:
            return [row["kind"] for row in self.main]

    def arrival(self, kind):
        with self.lock:
            return next(row["arrival_ns"] for row in self.main if row["kind"] == kind)

    def text(self, kind):
        with self.lock:
            return next(row["text"] for row in self.main if row["kind"] == kind)

    def model(self, kind):
        with self.lock:
            return next(row["model"] for row in self.main if row["kind"] == kind)


def _scenario(monkeypatch, stack, root, data, extra_args, plan=False, allowed_tools=(), extra_env=None,
              fallback=False, prepare=None):
    """Spawn the real binary against a fresh stub; returns (tui, stub, workspace)."""
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    workspace, home = root / "workspace", root / "home"
    workspace.mkdir()
    home.mkdir()
    (workspace / ".rustain").mkdir()
    # The operator config is a private copy taken now, so the grants must be in the workspace
    # config first: the harness writes them only in start(), after the copy, which would leave
    # the copy without them and park every Bash call on a permission decision.
    (workspace / ".rustain" / "config.toml").write_text(harness.workspace_config_text(list(allowed_tools)))
    (workspace / ".rustain" / "permissions.toml").write_text("")
    (workspace / ".env").write_text("")  # never copy a developer .env into the workspace
    if prepare is not None:
        prepare(workspace)
    binary = harness._resolve_binary()[0].resolve()
    assert binary.is_file(), f"RUSTAIN_TUI_BINARY does not name a file: {binary}"
    stub = _Stub(stack, plan, fallback)
    # The child env is exactly this literal allowlist plus the overrides below: no repository or
    # parent dotenv is read or copied, and no inherited credential or endpoint reaches the spawn.
    safe = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL") if name in os.environ}
    monkeypatch.setattr(harness, "_load_env", lambda: dict(safe))
    monkeypatch.setattr(harness, "ENV_FILE", root / "no-dotenv-file")
    env = {}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home / "xdg-config"),
               XDG_DATA_HOME=str(home / "xdg-data"), XDG_CACHE_HOME=str(home / "xdg-cache"),
               RUSTAIN_CONFIG_DIR=harness.operator_config_copy(workspace / ".rustain"), RUSTAIN_DATA_DIR=str(data),
               RUSTAIN_LOG_PATH=str(root / "runtime.log"), RUST_LOG="debug",
               ANTHROPIC_API_KEY=KEY, ANTHROPIC_AUTH_TOKEN="", ANTHROPIC_BASE_URL=stub.origin,
               RUSTAIN_MODELS_DEV_URL=stub.origin, NO_PROXY="*", no_proxy="*", TERM="xterm-256color")
    env.update(extra_env or {})
    original_spawn = harness.pexpect.spawn

    def spawn(command, *args, **kwargs):
        assert Path(command).resolve() == binary and kwargs["dimensions"] == (24, 80)
        assert kwargs["env"]["RUSTAIN_DATA_DIR"] == str(data)
        assert kwargs["env"]["ANTHROPIC_BASE_URL"] == stub.origin
        return original_spawn(command, *args, **kwargs)

    monkeypatch.setattr(harness.pexpect, "spawn", spawn)
    tui = _Tui(binary=binary, build=False, workspace=workspace, allowed_tools=list(allowed_tools),
               env_overrides=env, extra_args=extra_args)
    tui.check_server = stub.check
    stack.callback(tui.stop)
    tui.start()
    tui.child.delaybeforesend = 0
    return tui, stub, workspace


def _jsonl(path):
    raw = path.read_bytes()
    assert raw.endswith(b"\n") or not raw, f"torn final line in {path}"
    return [json.loads(line) for line in raw.decode("utf-8").splitlines()]


def _only_session_file(directory):
    files = sorted(directory.glob("*.jsonl"))
    return files[0] if len(files) == 1 else None


def _trace_paths(*roots):
    return [path for root in roots for path in Path(root).rglob("*")
            if "trace" in path.name.lower()]


def _fresh_data():
    # Protected session/data storage refuses roots in /tmp or the workspace: use the home.
    return Path(tempfile.mkdtemp(prefix=".r238-tui-", dir=harness.PROTECTED_DATA_PARENT))


def test_flagged_typed_and_queued_submissions_record_exact_spans(monkeypatch):
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-on-")))
            started_ns = time.time_ns()
            tui, stub, _workspace = _scenario(monkeypatch, stack, root, data, ["--record-local-traces"])
            _submit(tui, FIRST)
            _wait(tui, lambda s: HELD_PARTIAL in s, "held partial reply")
            assert stub.held.wait(30), "the first provider stream never reached the barrier"
            # Barrier snapshot: the call has no terminal yet, so no span may be on disk.
            held_files = [p for p in (data / "traces").rglob("*.jsonl")] if (data / "traces").exists() else []
            assert all(not p.read_bytes() for p in held_files), "a span was written before settlement"
            assert stub.kinds() == ["first"], stub.kinds()
            # Enter while the first turn streams: the message is queued, not sent.
            _submit(tui, QUEUED)
            stub.release_ns = time.time_ns()
            stub.release.set()
            _wait(tui, lambda s: QUEUED_REPLY in s, "queued turn reply")
            assert stub.kinds() == ["first", "queued"], stub.kinds()
            assert stub.arrival("queued") >= stub.release_ns, "queued prompt was sent before the first turn settled"

            trace_dir = data / "traces"
            spans_file = _wait_files(
                tui, lambda: (f := _only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 2 and f, "two recorded spans")
            tui.get_screen_text()
            spans = _jsonl(spans_file)
            assert len(spans) == 2, spans
            for span in spans:
                assert set(span) == SPAN_KEYS, span
                assert span["v"] == 1 and span["name"] == "rustain.provider.stream_completion"
                assert HEX32.fullmatch(span["traceId"]) and int(span["traceId"], 16) != 0
                assert HEX16.fullmatch(span["spanId"]) and int(span["spanId"], 16) != 0
                for key in ("startUnixNano", "endUnixNano"):
                    assert isinstance(span[key], str) and DECIMAL.fullmatch(span[key]), span
                assert int(span["endUnixNano"]) >= int(span["startUnixNano"])
                assert span["outcome"] == "ok"
            assert spans[0]["traceId"] != spans[1]["traceId"] and spans[0]["spanId"] != spans[1]["spanId"]
            first, second = spans
            # Intervals are measured, not stamped at settlement: the first brackets the barrier hold.
            assert int(first["startUnixNano"]) >= started_ns
            assert int(first["startUnixNano"]) <= stub.arrival("first") + SLACK_NS
            assert int(first["endUnixNano"]) >= stub.release_ns - SLACK_NS
            assert int(second["startUnixNano"]) >= int(first["endUnixNano"]) - SLACK_NS
            assert int(second["endUnixNano"]) <= time.time_ns() + SLACK_NS

            # File naming and mode; keyed by the same session as the ledger; one usage row per span.
            assert spans_file.parent == trace_dir and spans_file.suffix == ".jsonl"
            assert (spans_file.stat().st_mode & 0o777) == 0o600
            assert (trace_dir.stat().st_mode & 0o777) == 0o700
            usage_file = data / "usage" / spans_file.name
            usage = _wait_files(tui, lambda: usage_file.exists() and len(_jsonl(usage_file)) >= 2 and _jsonl(usage_file),
                                "two usage rows for the same session")
            assert len(usage) == 2
            # Neither prompts, replies, model nor credentials may reach a span row.
            blob = spans_file.read_text(encoding="utf-8")
            for forbidden in (FIRST, QUEUED, HELD_PARTIAL, QUEUED_REPLY, KEY, stub.origin, "claude", "model"):
                assert forbidden not in blob, forbidden
    finally:
        shutil.rmtree(data, ignore_errors=True)


def test_unflagged_typed_submission_creates_no_trace_path(monkeypatch):
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-off-")))
            tui, stub, workspace = _scenario(monkeypatch, stack, root, data, None)
            _submit(tui, CONTROL)
            _wait(tui, lambda s: CONTROL_REPLY in s, "control reply")
            assert stub.kinds() == ["control"], stub.kinds()
            # Settlement barrier: the admitted call's usage row proves the turn finished through run_turn.
            usage_file = _wait_files(tui, lambda: (f := _only_session_file(data / "usage")) is not None
                                     and f.stat().st_size > 0 and f, "the control turn's usage row")
            assert len(_jsonl(usage_file)) == 1
            # Bounded normal shutdown (Ctrl+Q) first: a span is only written when a call
            # settles, so absence is asserted once the process is gone, never before.
            tui.send("\x11")
            tui.child.expect(pexpect.EOF, timeout=30)
            assert not _trace_paths(data, workspace, root / "home"), _trace_paths(data, workspace, root / "home")
    finally:
        shutil.rmtree(data, ignore_errors=True)


def _shutdown(tui):
    """Bounded Ctrl+Q; answers the quit decision only if live work raised it."""
    tui.child.sendcontrol("q")
    deadline = time.monotonic() + 30
    answered = False
    while True:
        try:
            data = tui.child.read_nonblocking(size=65536, timeout=1)
        except pexpect.TIMEOUT:
            assert time.monotonic() < deadline, "TUI did not exit"
            continue
        except pexpect.EOF:
            break
        tui._stream.feed(data)
        if not answered and QUIT_FRAME in "\n".join(tui._screen.display):
            answered = True
            tui.child.send("y")
        assert time.monotonic() < deadline, "TUI did not exit"
    tui.child.close()
    assert tui.child.exitstatus == 0 and tui.child.signalstatus is None, (
        f"exitstatus={tui.child.exitstatus!r} signalstatus={tui.child.signalstatus!r}")


def test_plan_approval_generated_turn_has_usage_but_no_span(monkeypatch):
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-plan-")))
            # A loopback socket that must never be contacted: a would-be trace collector.
            collector = socket.socket()
            stack.callback(collector.close)
            collector.bind(("127.0.0.1", 0))
            collector.listen(8)
            collector.setblocking(False)
            # A valid https AC6 origin on an idle listener: an accidental exporter would dial it.
            # Scope: only this configured listener is asserted untouched, not all network.
            collector_url = f"https://127.0.0.1:{collector.getsockname()[1]}"
            tui, stub, workspace = _scenario(
                monkeypatch, stack, root, data, ["--record-local-traces"], plan=True,
                allowed_tools=["propose_plan"],
                extra_env={"OTEL_EXPORTER_OTLP_ENDPOINT": collector_url,
                           "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT": collector_url + "/v1/traces"})

            # Direct work: the typed prompt proposes a plan (tool use), then its tool result continues.
            _submit(tui, PLAN_PROMPT)
            _wait(tui, lambda s: "Plan:" in s and PLAN_CARD in s and PLAN_TASK in s, "rendered plan card")
            _wait(tui, lambda s: PLAN_DONE in s, "direct continuation reply")
            assert stub.kinds() == ["plan", "plan_result"], stub.kinds()
            trace_dir, usage_dir = data / "traces", data / "usage"
            spans_file = _wait_files(
                tui, lambda: (f := _only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 2 and f, "two direct spans")
            usage_file = usage_dir / spans_file.name
            _wait_files(tui, lambda: usage_file.exists() and len(_jsonl(usage_file)) >= 2, "two direct usage rows")

            # Real approval UI: wait for the settled decision frame (or its chip), then answer.
            rail = "[y] Approve  [e] Edit  [n] Reject  [Esc] Later"
            framed = lambda s: "┌ Decision: Plan" in s and rail in s and PLAN_CARD in s
            screen = _wait(tui, lambda s: framed(s) or "Needs you (1) ^X q" in s, "plan decision frame or its chip")
            if not framed(screen):
                listed = lambda s: "[Enter] Open  [Esc] Back  [Up/Down] Select" in s
                tui.send("\x18q")
                _wait(tui, listed, "Needs-you list")
                deadline = time.monotonic() + 0.8
                while time.monotonic() < deadline:
                    assert listed(tui.get_screen_text()), "list changed inside its inert window"
                tui.send("\r")
                _wait(tui, framed, "plan decision frame")
            # Frame keys are inert for a short window after first paint; observe it settle.
            deadline = time.monotonic() + 0.8
            while time.monotonic() < deadline:
                assert framed(tui.get_screen_text()), "plan frame changed inside its inert window"
            # Nothing generated may exist before the operator approves.
            assert stub.kinds() == ["plan", "plan_result"], stub.kinds()
            assert len(_jsonl(spans_file)) == 2 and len(_jsonl(usage_file)) == 2
            direct_span_bytes = spans_file.read_bytes()

            tui.send("y")
            _wait(tui, lambda s: GENERATED_REPLY in s, "generated execution reply")
            assert stub.kinds() == ["plan", "plan_result", "generated"], stub.kinds()
            _wait_files(tui, lambda: len(_jsonl(usage_file)) >= 3, "the generated request's usage row")
            _wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle after generated turn")
            _shutdown(tui)
            stub.check()

            # Settled and shut down: exactly the direct requests recorded spans, never the generated one.
            assert _only_session_file(trace_dir) == spans_file
            spans = _jsonl(spans_file)
            assert len(spans) == 2, spans
            assert len({span["spanId"] for span in spans}) == 2
            for span in spans:
                assert set(span) == SPAN_KEYS and span["outcome"] == "ok", span
            assert _only_session_file(usage_dir) == usage_file
            # The direct spans are byte-for-byte those captured before approval: the generated
            # turn neither appended to nor replaced them.
            assert spans_file.read_bytes() == direct_span_bytes
            usage = _jsonl(usage_file)
            assert len(usage) == 3, usage  # two direct requests + one generated, each its own row
            # One distinct (in, out) tuple per request, in request order, same session as the spans.
            assert [(row["usage"]["tokensIn"], row["usage"]["tokensOut"]) for row in usage] == [
                PLAN_USAGE["plan"], PLAN_USAGE["plan_result"], PLAN_USAGE["generated"]], usage
            assert all(row["sessionId"] == spans_file.stem for row in usage), usage
            # Canaries stay out of the trace; the collector socket was never contacted.
            blob = spans_file.read_text(encoding="utf-8")
            for forbidden in (PLAN_PROMPT, PLAN_TASK, PLAN_CARD, PLAN_DONE, GENERATED_REPLY, KEY,
                              stub.origin, collector_url, "claude", "model"):
                assert forbidden not in blob, forbidden
            with pytest.raises(BlockingIOError):
                collector.accept()
    finally:
        shutil.rmtree(data, ignore_errors=True)


def test_agent_model_fallback_turn_has_usage_but_no_span(monkeypatch):
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-fallback-")))
            tui, stub, _workspace = _scenario(
                monkeypatch, stack, root, data, ["--record-local-traces"], fallback=True,
                prepare=lambda ws: write_custom_agent(ws, AGENT_NAME, "synthetic fallback agent",
                                                      model=AGENT_MODEL))
            trace_dir, usage_dir = data / "traces", data / "usage"

            # Real activation entry (the @Agents/ popup): selecting the agent sends nothing.
            tui.send("@Agents/")
            _wait(tui, lambda s: AGENT_NAME in s, "the agent in the @Agents/ popup")
            tui.send(AGENT_NAME)
            _wait(tui, lambda s: f"@Agents/{AGENT_NAME}" in s, "the full agent name in the composer")
            tui.send_keys(DOWN, ENTER, ENTER)
            _wait(tui, lambda s: f"Agent: {AGENT_NAME}" in harness.status_row(s), "the active agent")
            assert stub.kinds() == [], stub.kinds()

            # Direct typed input: the pinned model is rejected, then the runtime itself re-submits.
            _submit(tui, FALLBACK_PROMPT)
            _wait(tui, lambda s: FALLBACK_REPLY in s, "the fallback turn's reply")
            assert stub.kinds() == ["rejected", "fallback"], stub.kinds()
            assert stub.model("rejected") == AGENT_MODEL
            assert stub.model("fallback") and stub.model("fallback") != AGENT_MODEL
            # The runtime replayed the very same typed input, not another turn.
            assert FALLBACK_PROMPT in stub.text("rejected") and FALLBACK_PROMPT in stub.text("fallback")
            spans_file = _wait_files(
                tui, lambda: (f := _only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 1 and f, "the rejected leg's span")
            usage_file = usage_dir / spans_file.name
            _wait_files(tui, lambda: usage_file.exists() and len(_jsonl(usage_file)) >= 2,
                        "usage rows for the rejected and the fallback request")
            _wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle after the fallback turn")
            # The span is appended after its call's usage row, so with the fallback's usage row
            # on disk and the TUI idle, nothing else is pending for this session's trace file.
            settled_span_bytes = spans_file.read_bytes()
            _shutdown(tui)
            stub.check()

            assert stub.kinds() == ["rejected", "fallback"], stub.kinds()
            assert _only_session_file(trace_dir) == spans_file
            spans = _jsonl(spans_file)
            assert len(spans) == 1, spans  # the admitted fallback request added no span
            span = spans[0]
            assert set(span) == SPAN_KEYS and span["name"] == "rustain.provider.stream_completion", span
            assert span["outcome"] == "provider_error", span
            assert HEX32.fullmatch(span["traceId"]) and HEX16.fullmatch(span["spanId"])
            # The one span belongs to the rejected request: it ends before the fallback was sent.
            assert int(span["startUnixNano"]) <= stub.arrival("rejected") + SLACK_NS
            assert int(span["endUnixNano"]) <= stub.arrival("fallback") + SLACK_NS
            assert spans_file.read_bytes() == settled_span_bytes

            assert _only_session_file(usage_dir) == usage_file
            usage = _jsonl(usage_file)
            assert len(usage) == 2, usage  # one row per admitted request, each in the same session
            assert all(row["sessionId"] == spans_file.stem for row in usage), usage
            rejected_row, fallback_row = usage
            assert rejected_row["model"] == AGENT_MODEL, rejected_row
            assert (rejected_row["usage"]["tokensIn"], rejected_row["usage"]["tokensOut"]) == (0, 0)
            assert rejected_row["provenance"] == "unknown" and fallback_row["provenance"] == "observed"
            assert fallback_row["model"] == stub.model("fallback"), fallback_row
            assert (fallback_row["usage"]["tokensIn"], fallback_row["usage"]["tokensOut"]) == PLAN_USAGE["fallback"]
            blob = spans_file.read_text(encoding="utf-8")
            for forbidden in (FALLBACK_PROMPT, FALLBACK_REPLY, AGENT_NAME, AGENT_MODEL, KEY, stub.origin,
                              "claude", "model"):
                assert forbidden not in blob, forbidden
    finally:
        shutil.rmtree(data, ignore_errors=True)


def test_agent_model_fallback_is_one_shot_when_default_also_rejected(monkeypatch):
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-oneshot-")))
            tui, stub, _workspace = _scenario(
                monkeypatch, stack, root, data, ["--record-local-traces"], fallback="reject_default",
                prepare=lambda ws: write_custom_agent(ws, AGENT_NAME, "synthetic fallback agent",
                                                      model=AGENT_MODEL))
            trace_dir, usage_dir = data / "traces", data / "usage"
            tui.send("@Agents/")
            _wait(tui, lambda s: AGENT_NAME in s, "the agent in the @Agents/ popup")
            tui.send(AGENT_NAME)
            _wait(tui, lambda s: f"@Agents/{AGENT_NAME}" in s, "the full agent name in the composer")
            tui.send_keys(DOWN, ENTER, ENTER)
            _wait(tui, lambda s: f"Agent: {AGENT_NAME}" in harness.status_row(s), "the active agent")
            assert stub.kinds() == [], stub.kinds()

            _submit(tui, FALLBACK_PROMPT)
            _wait_files(tui, lambda: stub.kinds() == ["rejected", "rejected_default"],
                        "the agent-model request and exactly one default-model replacement")
            assert stub.model("rejected") == AGENT_MODEL
            assert stub.model("rejected_default") != AGENT_MODEL
            assert FALLBACK_PROMPT in stub.text("rejected") and FALLBACK_PROMPT in stub.text("rejected_default")
            spans_file = _wait_files(
                tui, lambda: (f := _only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 1 and f, "the typed leg's span")
            usage_file = usage_dir / spans_file.name
            _wait_files(tui, lambda: usage_file.exists() and len(_jsonl(usage_file)) >= 2,
                        "usage rows for both rejected requests")
            _wait(tui, lambda s: SECOND_ERROR in s, "the replacement's own error on screen")
            _wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle after both rejections")
            _shutdown(tui)
            stub.check()

            # A loop would have sent a third request before the TUI went idle and exited.
            assert stub.kinds() == ["rejected", "rejected_default"], stub.kinds()
            spans = _jsonl(spans_file)
            assert len(spans) == 1 and spans[0]["outcome"] == "provider_error", spans
            assert int(spans[0]["endUnixNano"]) <= stub.arrival("rejected_default") + SLACK_NS
            usage = _jsonl(usage_file)
            assert [row["model"] for row in usage] == [AGENT_MODEL, stub.model("rejected_default")], usage
    finally:
        shutil.rmtree(data, ignore_errors=True)


def test_plan_task_fallback_bash_is_reaped_by_cancel_with_no_span(monkeypatch):
    """Approved plan task: model A is rejected pre-output, the runtime's replacement on the default
    model runs a real gate-held Bash, and the confirmed `!cancel-plan` `y` reaps that shell before
    the gate is released. Task 2 never starts; only the two direct requests recorded spans."""
    data = _fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-fbcancel-")))
            gates = []

            def prepare(ws):
                # Inside the workspace, like every other gated native scene.
                gates.append(_Gate(ws / "gate", "T238-GATE-TAIL"))
                stack.callback(gates[0].close)
                write_custom_agent(ws, AGENT_NAME, "synthetic fallback agent", model=AGENT_MODEL)

            tui, stub, _workspace = _scenario(
                monkeypatch, stack, root, data, ["--record-local-traces"], plan="bash",
                allowed_tools=["propose_plan", "Bash"], fallback="generated_only", prepare=prepare)
            gate = gates[0]
            stub.bash_command = gate.command
            trace_dir, usage_dir = data / "traces", data / "usage"

            tui.send("@Agents/")
            _wait(tui, lambda s: AGENT_NAME in s, "the agent in the @Agents/ popup")
            tui.send(AGENT_NAME)
            _wait(tui, lambda s: f"@Agents/{AGENT_NAME}" in s, "the full agent name in the composer")
            tui.send_keys(DOWN, ENTER, ENTER)
            _wait(tui, lambda s: f"Agent: {AGENT_NAME}" in harness.status_row(s), "the active agent")

            # Direct work on the agent's model: the plan proposal and its tool-result continuation.
            _submit(tui, PLAN_PROMPT)
            _wait(tui, lambda s: PLAN_DONE in s, "direct continuation reply")
            assert stub.kinds() == ["plan", "plan_result"], stub.kinds()
            assert stub.model("plan") == AGENT_MODEL and stub.model("plan_result") == AGENT_MODEL
            spans_file = _wait_files(
                tui, lambda: (f := _only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 2 and f, "two direct spans")
            usage_file = usage_dir / spans_file.name
            _wait_files(tui, lambda: usage_file.exists() and len(_jsonl(usage_file)) >= 2, "two direct usage rows")
            _wait(tui, lambda s: not tui._screen.cursor.hidden and _ready(s), "idle before approval")
            direct_span_bytes = spans_file.read_bytes()

            _answer_decision(tui, "Plan card", "[y] Approve", "y", "the plan card", PLAN_CARD)
            _answer_decision(tui, "Delegate task", "[l] Run locally", "l", "the first task's delegation choice",
                             "Delegate Task 1?")
            try:
                _wait_files(tui, lambda: gate.read_pid() is not None, "the replacement's Bash started marker")
            except AssertionError as error:
                stub.check()  # a loopback handler failure is the real cause when present
                with stub.lock:
                    seen = [(row["kind"], row["model"]) for row in stub.main]
                raise AssertionError(
                    f"{error}\nrequests (kind, model): {seen}\nstarted marker exists: {gate.started.exists()}"
                    f"\nscreen:\n{tui.get_screen_text()}") from error
            pid = gate.pid
            # Rejected pre-output on model A, then replayed once on another model, which runs Bash.
            assert stub.kinds() == ["plan", "plan_result", "rejected", "generated"], stub.kinds()
            assert stub.model("rejected") == AGENT_MODEL
            assert stub.model("generated") != AGENT_MODEL
            assert PLAN_TASK in stub.text("rejected") and PLAN_TASK in stub.text("generated")
            assert _alive(pid) and not gate.completed.exists()

            _chat_focus(tui)
            _palette_command(tui, "cancel-plan", "!cancel-plan")
            _answer_decision(tui, "Cancel plan", "[y] Cancel all", "y", "the cancel-plan card", PLAN_CARD)
            # Ordering: the shell must be gone before the TUI settles (no gate release, no Ctrl+C).
            deadline = time.monotonic() + 30
            while True:
                screen = tui.get_screen_text()
                if not _alive(pid):
                    break
                assert not _ready(screen) and "cancelled" not in screen.lower(), screen
                assert time.monotonic() < deadline, f"the replacement's held Bash was not reaped:\n{screen}"
            assert not gate.completed.exists()
            gate.release()  # the shell is gone; a late token must change nothing
            _wait(tui, lambda s: _ready(s), "the cancelled plan to settle", timeout=60)
            _hold(tui, lambda s: not gate.completed.exists()
                  and stub.kinds() == ["plan", "plan_result", "rejected", "generated"],
                  "no later task, tool-result continuation or retry", seconds=1.5)
            _shutdown(tui)
            stub.check()

            # Only the two direct requests recorded spans: neither the rejected generated request
            # nor its replacement did, and the settled direct rows are unchanged.
            assert _only_session_file(trace_dir) == spans_file
            assert spans_file.read_bytes() == direct_span_bytes
            spans = _jsonl(spans_file)
            assert len(spans) == 2 and all(span["outcome"] == "ok" for span in spans), spans
            usage = _jsonl(usage_file)
            assert [(row["usage"]["tokensIn"], row["usage"]["tokensOut"]) for row in usage[:2]] == [
                PLAN_USAGE["plan"], PLAN_USAGE["plan_result"]], usage
            assert all(row["sessionId"] == spans_file.stem for row in usage), usage
            blob = spans_file.read_text(encoding="utf-8")
            for forbidden in (PLAN_TASK, LATER_TASK, gate.tail, AGENT_MODEL, KEY, stub.origin):
                assert forbidden not in blob, forbidden
    finally:
        shutil.rmtree(data, ignore_errors=True)
