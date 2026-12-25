"""Shared fixture of the 27.2 background-task witnesses (PTY, ask, ACP and daemon).

One scripted Anthropic-wire endpoint (`Stub`) plays the parent's model, every background child
and the auxiliary calls, and records the structure and the raw bytes of every request it gets:
what the binary sent is the evidence, never a decision made by a mock. Nothing synchronises on a
sleep: a child's reply is held at a barrier until the test releases it, a parent's reply can be
held the same way, and the stub notices (without waiting for anything else) when a held
connection was closed by the binary. `Leg` builds one isolated world (workspace, HOME, config,
data, binary) and starts the TUI, `rustain ask`, the ACP server or the daemon in it.

Shipped words (`WORDS`, `REFUSALS`) are gathered in one place: they are what the product says
today, taken from the source of slice 1-3; a wording change is one edit here, not one per test.
"""
from __future__ import annotations

from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import queue
import re
import select
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


import harness
import test_story_23_8_trace_capture as base

KEY = "sk-ant-27-2-loopback-key-canary"
SENTINEL = "T272-CHILD-"
WAKE_REPLY = "T272-WAKE-REPLY"
PARENT_DONE = "T272-PARENT-DONE"
HANDLE_RE = re.compile(r"owned-h-[0-9a-f]{32}")
ALIAS_RE = re.compile(r"owned-a-[0-9a-f]{32}")
SPOOL_RE = re.compile(r"owned-s-[0-9a-f]{32}")
LABEL_RE = re.compile(r"^t272 (\w+)")
CHILD_RE = re.compile(r"CHILDMARK-(\w+)")
MARKER_RE = re.compile(r"\[conversation delivery (conv\.\d+\.[0-9a-f]+)\]")

#: What the binary says. Slice 1 text is verbatim from `owned_tasks.rs` / `subagent_provider.rs`.
WORDS = {
    "denied": "That task output is not available to this caller.",
    "not_available": "Background tasks are not available.",
    "started": "background task(s); wake:",
    "owned_child": "(owned child)",
    "supervisor": "parent supervisor",
    "launch_refused": "Subagent launch refused:",
    "host_prefix": "background tasks are not available here:",
}

#: The reason a host that starts no background work gives the model, and the refusals of
#: `validate_batch` and `OwnedRefusal`.
REFUSALS = {
    "ask": "ask is one-shot",
    "acp": "ACP requires client prompts",
    "route": "Background tasks need a parent route that can prove delivery",
    "batch": "A call may start at most",
    "wake_all": "One wake carries at most",
    "wake_each": "This parent can be woken",
    "allowance": "there is no positive, enforceable child allowance left",
    "lineage": "this delegation has no background work left",
    "route_child": "the route cannot be accepted, metered or priced for background work",
}

LIMIT = 90

PROFILE = """
name = "owned"
description = "27.2 witness: coding plus background tasks"
extends = "coding"

[tools]
adapter = "composite"

[tools.config.background_tasks]
enabled = {enabled}
lineage_work_limit = {lineage}
{extra}
"""
PROFILE_OFF = """
name = "owned"
description = "27.2 witness: coding, background tasks off"
extends = "coding"

[tools]
adapter = "composite"
"""
CONFIG = """
active_profile = "owned"
{subagents}
"""


def _event(obj):
    return base._event(obj)


def blocks_stream(blocks, usage=(5, 5), stop="tool_use"):
    """One assistant message of tool_use blocks: `blocks` is `[(name, input), ...]`."""
    events = [{"type": "message_start", "message": {"usage": {"input_tokens": usage[0]}}}]
    for index, (name, payload) in enumerate(blocks):
        events += [
            {"type": "content_block_start", "index": index,
             "content_block": {"type": "tool_use", "id": f"toolu_t272_{index}", "name": name}},
            {"type": "content_block_delta", "index": index,
             "delta": {"type": "input_json_delta", "partial_json": json.dumps(payload)}},
            {"type": "content_block_stop", "index": index},
        ]
    events += [
        {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": usage[1]}},
        {"type": "message_stop"},
    ]
    return b"".join(map(_event, events))


def user_texts(body):
    out = []
    for message in body.get("messages") or []:
        if not isinstance(message, dict) or message.get("role") != "user":
            continue
        content = message.get("content")
        if isinstance(content, str):
            out.append(content)
        elif isinstance(content, list):
            out.extend(part["text"] for part in content
                       if isinstance(part, dict) and isinstance(part.get("text"), str))
    return out


def _is_tool_result_message(message):
    content = message.get("content") if isinstance(message, dict) else None
    return (isinstance(message, dict) and message.get("role") == "user" and isinstance(content, list)
            and any(isinstance(part, dict) and part.get("type") == "tool_result" for part in content))


def tool_results(body):
    """`(is_error, text)` of every tool result in the LAST message of a request."""
    messages = body.get("messages") or []
    if not messages or not _is_tool_result_message(messages[-1]):
        return []
    out = []
    for part in messages[-1]["content"]:
        if isinstance(part, dict) and part.get("type") == "tool_result":
            content = part.get("content")
            if isinstance(content, list):
                content = "\n".join(p.get("text", "") for p in content if isinstance(p, dict))
            out.append((bool(part.get("is_error")), content if isinstance(content, str) else json.dumps(content)))
    return out


def _turn_shape(body):
    """The last non-tool-result user message and the tool-result rounds that follow it."""
    messages = body.get("messages") or []
    start = None
    for index in range(len(messages) - 1, -1, -1):
        message = messages[index]
        if isinstance(message, dict) and message.get("role") == "user" and not _is_tool_result_message(message):
            start = index
            break
    if start is None:
        return "", 0
    rounds = sum(1 for message in messages[start + 1:] if _is_tool_result_message(message))
    texts = user_texts({"messages": [messages[start]]})
    return "\n".join(texts), rounds


def peer_closed(connection):
    """The binary closed this connection (the held request was cancelled)."""
    try:
        readable, _, _ = select.select([connection], [], [], 0)
        return bool(readable) and connection.recv(1, socket.MSG_PEEK) == b""
    except (OSError, ValueError):
        return True


class Stub:
    """Loopback Anthropic Messages server for the parent and its background children.

    A request is a *child* request when no user text of it starts with `t272 ` and its last user
    text carries `CHILDMARK-<tag>`: the reply is `child_text[tag]` (default `T272-CHILD-<tag>-DONE`)
    and is held until `release(tag)` unless the tag is in `free`; `child_error` answers HTTP 500
    instead and `child_usage[tag]` sets its (input, output) tokens. A *parent* request is scripted
    by its turn: `script[label]` for a typed `t272 <label>` turn, `wake_script[n]` for the n-th wake
    turn (named by its delivery marker); each lists one step per model request of the turn:
    `("task", input)`, `("tool", name, input)`, `("tools", [(name, input), ...])` or `("text", t)`,
    or a callable taking the stub and returning one of them (a step that needs what an earlier
    request showed, such as a handle).
    Past its script a turn says `T272-PARENT-DONE` (typed) or `T272-WAKE-REPLY-<n>` (wake).
    `parent_hold[kind]` holds the reply of the request of that kind (`typed:<label>`, `wake:<n>`,
    `continuation:<label>`) behind `(started, release)` events. Tool-free requests are auxiliary.
    """

    def __init__(self, stack):
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.rows = []
        self.script = {}
        self.wake_script = {}
        self.child_text = {}
        self.child_usage = {}
        self.child_error = set()
        self.free = set()
        self.started = {}
        self.released = {}
        self.finished = {}
        self.aborted = {}
        self.parent_hold = {}
        self.parent_held = {}
        self.wake_numbers = {}
        self.wake_fail = set()
        self.closing = False
        owner = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def respond(self, content, kind="application/json", status=200):
                self.send_response(status)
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
                    reply = owner.answer(body)
                    if reply is None:
                        self.respond(b'{"type":"error","error":{"type":"api_error","message":"scripted failure"}}',
                                     status=500)
                        return
                    head, tail, hold, tag = reply
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    self.wfile.write(f"{len(head):x}\r\n".encode() + head + b"\r\n")
                    self.wfile.flush()
                    if hold is not None:
                        started, release = hold
                        started.set()
                        deadline = time.monotonic() + LIMIT
                        while not release.wait(0.05):
                            if peer_closed(self.connection):
                                if tag is not None:
                                    owner.event(owner.aborted, tag).set()
                                self.close_connection = True
                                return
                            assert time.monotonic() < deadline, "a held reply was never released"
                    if tail:
                        self.wfile.write(f"{len(tail):x}\r\n".encode() + tail + b"\r\n")
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                    if tag is not None:
                        owner.event(owner.finished, tag).set()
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
            for table in (self.released,):
                for event in table.values():
                    event.set()
            for _started, release in self.parent_hold.values():
                release.set()
            self.server.shutdown()
            self.server.server_close()
            self.thread.join(timeout=5)
            assert not self.thread.is_alive(), "stub did not stop"
            self.check()

        stack.callback(close)

    # -- the model ----------------------------------------------------------------------

    def event(self, table, key):
        with self.lock:
            return table.setdefault(key, threading.Event())

    def _child(self, tag):
        if tag in self.child_error:
            return None
        usage = self.child_usage.get(tag, (5, 5))
        text = self.child_text.get(tag, f"{SENTINEL}{tag}-DONE")
        started = self.event(self.started, tag)
        if tag in self.free:
            started.set()
            return base._start_text(text, usage[0]), base._finish(usage[1]), None, tag
        return (base._start_text(text, usage[0]), base._finish(usage[1]),
                (started, self.event(self.released, tag)), tag)

    def _step(self, step, kind):
        if callable(step):
            step = step(self)
        if step[0] == "task":
            return blocks_stream([("task", step[1])]), b""
        if step[0] == "tool":
            return blocks_stream([(step[1], step[2])]), b""
        if step[0] == "tools":
            return blocks_stream(step[1]), b""
        return base._start_text(step[1]), base._finish()

    def answer(self, body):
        texts = user_texts(body)
        raw = json.dumps(body, ensure_ascii=False)
        tools = [tool.get("name") for tool in body.get("tools") or []]
        turn_text, rounds = _turn_shape(body)
        parent_family = any(LABEL_RE.match(text) for text in texts)
        wake_marker = MARKER_RE.search(turn_text)
        child_tags = CHILD_RE.findall(turn_text)
        tag = None
        hold = None
        if not parent_family and child_tags:
            tag = child_tags[-1]
            kind = f"child:{tag}"
            reply = self._child(tag)
            self._record(kind, body, raw, texts, tools)
            return reply
        if not tools:
            kind = "aux"
            head, tail = base._start_text("T272 aux"), base._finish()
        else:
            if wake_marker:
                marker = wake_marker.group(1)
                with self.lock:
                    number = self.wake_numbers.setdefault(marker, len(self.wake_numbers) + 1)
                steps = self.wake_script.get(number, [])
                kind = f"wake:{number}" if rounds == 0 else f"wakecont:{number}"
                default = ("text", f"{WAKE_REPLY}-{number}")
            else:
                label = None
                for text in reversed(texts):
                    match = LABEL_RE.match(text)
                    if match:
                        label = match.group(1)
                        break
                steps = self.script.get(label, [])
                kind = f"typed:{label}" if rounds == 0 else f"continuation:{label}"
                default = ("text", f"{PARENT_DONE}-{label}")
            if kind.startswith("wake:") and number in self.wake_fail:
                self._record(kind, body, raw, texts, tools)
                return None
            step = steps[rounds] if rounds < len(steps) else default
            head, tail = self._step(step, kind)
            hold = self.parent_hold.get(kind)
            if hold is not None:
                self.parent_held[kind] = hold[0]
        self._record(kind, body, raw, texts, tools)
        return head, tail, hold, None

    def _record(self, kind, body, raw, texts, tools):
        with self.lock:
            self.rows.append({
                "kind": kind,
                "tools": tools,
                "schema": {tool.get("name"): tool.get("input_schema") for tool in body.get("tools") or []},
                "results": tool_results(body),
                "sentinels": sorted(set(re.findall(rf"{SENTINEL}\w[\w-]*", raw))),
                "raw": raw,
                "texts": texts,
                "turn_text": _turn_shape(body)[0],
            })

    # -- test API -----------------------------------------------------------------------

    def check(self):
        try:
            error = self.errors.get_nowait()
        except queue.Empty:
            return
        raise AssertionError(f"loopback handler failed:\n{error}")

    def kinds(self):
        with self.lock:
            return [row["kind"] for row in self.rows]

    def live(self, tag):
        return self.event(self.started, tag)

    def release(self, tag):
        self.event(self.released, tag).set()

    def done(self, tag):
        """Set once the stub wrote the child's whole reply (after `release`)."""
        return self.event(self.finished, tag)

    def gone(self, tag):
        """Set when the binary closed the held connection of a child: it was cancelled."""
        return self.event(self.aborted, tag)

    def hold_parent(self, kind):
        self.parent_hold[kind] = (threading.Event(), threading.Event())
        return self.parent_hold[kind]

    def rows_of(self, prefix):
        with self.lock:
            return [{k: v for k, v in row.items() if k != "raw"} for row in self.rows
                    if row["kind"].startswith(prefix)]

    def raw_of(self, prefix):
        with self.lock:
            return [row["raw"] for row in self.rows if row["kind"].startswith(prefix)]

    def wakes(self):
        return [row for row in self.rows_of("wake:")]

    def children(self, tag=None):
        rows = self.rows_of("child:")
        return rows if tag is None else [row for row in rows if row["kind"] == f"child:{tag}"]

    def parent_posts(self):
        return [row for row in self.rows_of("") if not row["kind"].startswith(("child:", "aux"))]

    def results_after(self, kind_prefix):
        """Tool results the model was told in requests of one kind, in order."""
        return [r for row in self.rows_of(kind_prefix) for r in row["results"]]


def task_call(*tags, wake="each", extra=None, prompt="do the work"):
    members = [{"description": f"work {tag}", "prompt": f"CHILDMARK-{tag} {prompt}"} for tag in tags]
    call = {"background": True, "tasks": members, "wake": wake}
    call.update(extra or {})
    return ("task", call)


def follow_up(handle, tag, prompt="recall the fact"):
    return ("task", {"task_id": handle, "description": f"follow up {tag}",
                     "prompt": f"CHILDMARK-{tag} {prompt}"})


def blocking(tag, prompt="do the work", **extra):
    return ("task", {"description": f"work {tag}", "prompt": f"CHILDMARK-{tag} {prompt}", **extra})


def handles_in(text):
    return HANDLE_RE.findall(text)


def handles_seen(stub, kind_prefix="continuation:"):
    """Every distinct handle the model was shown, in the order it first saw them."""
    seen = []
    for raw in stub.raw_of(kind_prefix):
        for handle in HANDLE_RE.findall(raw):
            if handle not in seen:
                seen.append(handle)
    return seen


def first_handle(stub, kind_prefix="continuation:"):
    seen = handles_seen(stub, kind_prefix)
    return seen[0] if seen else None


# ── the world ───────────────────────────────────────────────────────────────


class Leg:
    """One isolated world with a stub: workspace, HOME, operator config, data, the binary."""

    def __init__(self, monkeypatch, stack, root, *, background=True, enabled=True, lineage=8,
                 subagents='[subagents]\nchild_token_limit = 200000\nchild_time_limit_secs = 600\n',
                 profile_extra="", allowed=("Read",), conversation=""):
        monkeypatch.setattr(harness, "TERM_COLS", 80)
        monkeypatch.setattr(harness, "TERM_ROWS", 24)
        self.stack = stack
        self.root = root
        self.workspace, self.home = root / "workspace", root / "home"
        self.workspace.mkdir()
        self.home.mkdir()
        self.data = Path(tempfile.mkdtemp(prefix=".r272-tui-", dir=harness.PROTECTED_DATA_PARENT))
        stack.callback(lambda: shutil.rmtree(self.data, ignore_errors=True))
        config = self.workspace / ".rustain"
        (config / "profiles").mkdir(parents=True)
        (config / "config.toml").write_text(
            harness.workspace_config_text(list(allowed)) + CONFIG.format(subagents=subagents))
        profile = (PROFILE.format(enabled=str(enabled).lower(), lineage=lineage, extra=profile_extra)
                   if background else PROFILE_OFF) + conversation
        (config / "profiles" / "owned.toml").write_text(profile)
        (config / "permissions.toml").write_text("")
        (self.workspace / ".env").write_text("")
        self.binary = harness._resolve_binary()[0].resolve()
        assert self.binary.is_file(), f"RUSTAIN_TUI_BINARY does not name a file: {self.binary}"
        assert "debug" in self.binary.parts and "release" not in self.binary.parts, self.binary
        self.stub = Stub(stack)
        safe = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL") if name in os.environ}
        monkeypatch.setattr(harness, "_load_env", lambda: dict(safe))
        monkeypatch.setattr(harness, "ENV_FILE", root / "no-dotenv-file")
        self.log_dir = root / "logs"
        self.log_dir.mkdir()
        self.env = {
            **safe,
            "HOME": str(self.home), "XDG_CONFIG_HOME": str(self.home / "xdg-config"),
            "XDG_DATA_HOME": str(self.home / "xdg-data"), "XDG_CACHE_HOME": str(self.home / "xdg-cache"),
            "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(config),
            "RUSTAIN_DATA_DIR": str(self.data), "RUSTAIN_LOG_PATH": str(self.log_dir / "runtime.log"),
            "RUST_LOG": "debug", "ANTHROPIC_API_KEY": KEY, "ANTHROPIC_AUTH_TOKEN": "",
            "ANTHROPIC_BASE_URL": self.stub.origin, "RUSTAIN_MODELS_DEV_URL": self.stub.origin,
            "NO_PROXY": "*", "no_proxy": "*", "TERM": "xterm-256color",
        }

    # -- front doors ------------------------------------------------------------------

    def tui(self, args=None, fresh=True, extra_env=None):
        env = {**self.env, **(extra_env or {})}
        tui = base._Tui(binary=self.binary, build=False, fresh=fresh, workspace=self.workspace,
                        allowed_tools=["Read"], env_overrides=env, extra_args=args)
        tui.check_server = self.stub.check
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        return tui

    def ask(self, prompt, *flags):
        """`rustain ask PROMPT`: one process, to completion."""
        done = subprocess.run([str(self.binary), "ask", prompt, *flags, "--output-format", "json"],
                              cwd=self.workspace, env=self.env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=LIMIT)
        self.stub.check()
        return done

    def acp(self):
        client = Acp(self)
        self.stack.callback(client.close)
        return client

    def daemon(self, extra_env=None):
        """Start the daemon and wait structurally for its socket to send the attach challenge."""
        from test_story_21_3_keymap_truth import _permission_daemon
        _permission_daemon(self.stack, self.workspace, {**self.env, **(extra_env or {})}, self.log_dir)

    # -- what the binary wrote ----------------------------------------------------------

    def ledger(self):
        rows = []
        for path in sorted((self.data / "usage").glob("*.jsonl")):
            rows += [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
        return rows

    def child_rows(self):
        return [row for row in self.ledger() if row.get("child")]

    def protected_files(self):
        return sorted(self.data.rglob("protected/*.out"))


class Acp:
    """`rustain acp` over stdio: newline-delimited JSON-RPC, every read bounded."""

    def __init__(self, leg):
        self.proc = subprocess.Popen([str(leg.binary), "acp"], cwd=leg.workspace, env=leg.env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, text=True, bufsize=1)
        self.lines = queue.Queue()
        self.seen = []
        self.workspace = str(leg.workspace)
        threading.Thread(target=self._pump, daemon=True).start()
        self.send(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        self.wait_for(1)

    def _pump(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, ident, method, params):
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method,
                                          "params": params}) + "\n")
        self.proc.stdin.flush()

    def wait_for(self, ident, timeout=LIMIT):
        deadline = time.monotonic() + timeout
        while True:
            for value in self.seen:
                if value.get("id") == ident and "method" not in value:
                    return value
            remaining = deadline - time.monotonic()
            assert remaining > 0, f"no ACP response for {ident}: {self.seen}"
            try:
                line = self.lines.get(timeout=min(remaining, 1.0))
            except queue.Empty:
                continue
            assert line is not None, f"ACP stdout closed before response {ident}: {self.seen}"
            try:
                self.seen.append(json.loads(line))
            except ValueError:
                self.seen.append({"raw": line})

    def new_session(self, ident=2):
        self.send(ident, "session/new", {"cwd": self.workspace, "mcpServers": []})
        return self.wait_for(ident)["result"]["sessionId"]

    def prompt(self, session, text, ident=3):
        self.send(ident, "session/prompt",
                  {"sessionId": session, "prompt": [{"type": "text", "text": text}]})
        return self.wait_for(ident)

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.close()
                self.proc.wait(timeout=10)
            except (subprocess.TimeoutExpired, OSError):
                self.proc.kill()
                self.proc.wait(timeout=10)


@contextmanager
def leg(monkeypatch, **options):
    """One world with a stub; yields the `Leg`. Always checks the stub's handler errors."""
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r272-")))
        world = Leg(monkeypatch, stack, root, **options)
        yield world
        world.stub.check()


# ── TUI helpers ────────────────────────────────────────────────────────────


def start(tui, stub, label, steps):
    """Submit `t272 <label>` with the parent's scripted steps."""
    stub.script[label] = steps
    base._submit(tui, f"t272 {label}")


def wait_until(tui, predicate, label, timeout=LIMIT):
    """Bounded structural wait on stub state, pumping the PTY so the TUI never stalls."""
    return base._wait_files(tui, predicate, label, timeout)


def wait_screen(tui, predicate, label, timeout=LIMIT):
    return base._wait(tui, predicate, label, timeout)


def wait_wakes(tui, stub, count, label):
    wait_until(tui, lambda: len(stub.wakes()) >= count, label)


def finished(tui, stub, label):
    """The parent's typed turn `label` is over: its closing reply shows on the screen."""
    wait_screen(tui, lambda s: f"{PARENT_DONE}-{label}" in s, f"{label}: the parent's turn to finish")


def pump(tui, reads=12):
    """A bounded NEGATIVE observation: pump the PTY a fixed number of reads, then look again."""
    for _ in range(reads):
        tui.get_screen_text()


def refusal_text(stub, kind_prefix="continuation:"):
    results = stub.results_after(kind_prefix)
    assert results, f"no tool result reached the model: {stub.kinds()}"
    return results[-1][1]


def park_only_live_child(tui):
    """Open Mission Control's Agents tab and pause the one live child row (`p`)."""
    from keys import CTRL_X, ESC
    tui.send(CTRL_X)
    wait_screen(tui, lambda s: any(l.strip().startswith("\u250c") and "Ctrl+X" in l for l in s.split("\n")),
                "the Ctrl+X leader menu")
    tui.send("s")
    wait_screen(tui, lambda s: "Mission Control \u00b7 Agents" in s, "the Agents tab")
    tui.send("p")
    screen = wait_screen(tui, lambda s: "Suspended" in s, "the child's actual Suspended state")
    tui.send(ESC)
    return screen
