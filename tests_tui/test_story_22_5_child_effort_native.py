"""22-5 (row 5r) AC3: a spawned subagent's provider request carries the resolved effort.

The real default binary at 80x24 in the local TUI (the surface that offers the `task` tool: the
daemon, ACP and headless `ask` toolsets do not advertise it, so there a model-forged `task` call
is "Tool not found"), a loopback Anthropic-wire stub that records every request, an operator
config directory under the runner's home whose `config.toml` sets `effort = "high"` and
auto-allows `task`, isolated HOME and data, no paid API.

The stub answers the parent turn with three real `task` calls (agent definitions `lowfx` with
`effort: low`, `maxfx` with `effort: max`, `plainfx` with none; the third call also carries a
forged `__parent_effort: "max"` in its input). Real in-process children run against the same
stub. A parent request is told apart from a child's by the offered `task` tool (the recursion
guard withholds it from children).

Proven: every parent request carries `high`; the `low` definition lowers its child to `low`; the
`max` definition is capped to the parent's `high`; no definition inherits `high`, and the forged
key changes nothing.
The lane (`native_nightly`) is assigned by tests_tui/lanes.json, not by a marker in this file.
"""
from contextlib import ExitStack
import json
from pathlib import Path
import queue
import tempfile
import threading
import traceback
from urllib.parse import urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import harness

import test_story_23_8_trace_capture as base
from test_story_6_0a_cancellation import _ready

DONE = "T225-ALL-DONE"
GO = "t225 go"
# A model with adaptive thinking, so every effort tier is distinguishable on the wire (the default
# child model resolves to manual budgets that the answer headroom flattens).
CHILD_MODEL = "claude-sonnet-4-6"


def _tool_stream(tool_id, name, payload):
    """A tool call preceded by a signed thinking block, as the vendor sends with thinking on: the
    product replays it on the loop's continuation, so the continuation keeps its effort."""
    return b"".join(map(base._event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": 7}}},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "T225 plan"}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-t225"}},
        {"type": "content_block_stop", "index": 0},
        {"type": "content_block_start", "index": 1,
         "content_block": {"type": "tool_use", "id": tool_id, "name": name}},
        {"type": "content_block_delta", "index": 1,
         "delta": {"type": "input_json_delta", "partial_json": json.dumps(payload)}},
        {"type": "content_block_stop", "index": 1},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}},
        {"type": "message_stop"},
    ]))


class _Stub:
    """Loopback Anthropic server: tool-carrying requests are answered from an ordered script."""

    def __init__(self, stack, steps):
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.steps = list(steps)
        self.requests = []  # parsed bodies of every streamed model request, in arrival order
        self.closing = False
        owner = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def respond(self, content):
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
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
                    if not body.get("tools") and "T225-PROMPT-" not in json.dumps(body):
                        head, tail = base._start_text("T225 aux"), base._finish()
                    else:
                        with owner.lock:
                            step = len(owner.requests)
                            owner.requests.append(body)
                        assert step < len(owner.steps), f"unscripted model request #{step}"
                        kind, *rest = owner.steps[step]
                        if kind == "tool":
                            head, tail = _tool_stream(rest[0], "task", rest[1]), b""
                        else:
                            head, tail = base._start_text(rest[0] + "\n"), base._finish()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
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


def _is_parent(body):
    return any(tool.get("name") == "task" for tool in body.get("tools") or [])


def _wire_effort(body):
    """What the request asks of the model's thinking, as the Anthropic wire spells it."""
    effort = (body.get("output_config") or {}).get("effort")
    if effort:
        return effort
    thinking = body.get("thinking") or {}
    if thinking.get("type") == "enabled":
        return f"budget:{thinking.get('budget_tokens')}"
    return thinking.get("type", "none")


def _agent(workspace, name, effort):
    agents = workspace / ".claude" / "agents"
    agents.mkdir(parents=True, exist_ok=True)
    line = f"effort: {effort}\n" if effort else ""
    (agents / f"{name}.md").write_text(
        f"---\nname: {name}\ndescription: T225 child {name}\nmodel: {CHILD_MODEL}\n{line}---\nAnswer briefly.\n")


def _task(kind, **extra):
    return {"description": f"T225 {kind}", "prompt": f"T225-PROMPT-{kind}", "subagent_type": kind, **extra}


def test_spawned_child_requests_carry_the_resolved_effort_capped_by_the_parent(monkeypatch):
    steps = [
        ("tool", "toolu_t225_1", _task("lowfx")),
        ("text", "T225-CHILD-LOW"),
        ("tool", "toolu_t225_2", _task("maxfx")),
        ("text", "T225-CHILD-MAX"),
        # The model tries to forge the trusted effort key in the call's own input.
        ("tool", "toolu_t225_3", _task("plainfx", __parent_effort="max")),
        ("text", "T225-CHILD-PLAIN"),
        ("text", DONE),
    ]
    data = base._fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r225-tui-")))

            def prepare(workspace):
                _agent(workspace, "lowfx", "low")
                _agent(workspace, "maxfx", "max")
                _agent(workspace, "plainfx", None)
                (workspace / ".rustain" / "config.toml").write_text(
                    'effort = "high"\n' + harness.workspace_config_text(["task", "Read"]))

            monkeypatch.setattr(base, "_Stub", lambda stack, plan=False, fallback=False: _Stub(stack, steps))
            tui, stub, _workspace = base._scenario(
                monkeypatch, stack, root, data, [], allowed_tools=["task", "Read"], prepare=prepare)
            base._wait(tui, _ready, "the TUI to be ready")
            base._submit(tui, GO)
            base._wait(tui, lambda screen: DONE in screen, "the parent's final answer", timeout=120)
            stub.check()

            requests = list(stub.requests)
            assert len(requests) == 7, [r.get("model") for r in requests]
            parents = [r for r in requests if _is_parent(r)]
            children = [r for r in requests if not _is_parent(r)]
            assert (len(parents), len(children)) == (4, 3), [_is_parent(r) for r in requests]
            assert [_wire_effort(p) for p in parents] == ["high"] * 4, [_wire_effort(p) for p in parents]

            def child(marker):
                found = [c for c in children if marker in json.dumps(c)]
                assert len(found) == 1, (marker, len(found))
                return found[0]

            assert _wire_effort(child("T225-PROMPT-lowfx")) == "low", "a definition can lower the child"
            assert _wire_effort(child("T225-PROMPT-maxfx")) == "high", "a definition never raises above the parent"
            assert _wire_effort(child("T225-PROMPT-plainfx")) == "high", \
                "no definition inherits the parent; a forged __parent_effort changes nothing"
    finally:
        import shutil
        shutil.rmtree(data, ignore_errors=True)
