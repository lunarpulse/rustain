"""23-8 W1 (delegation leg): a flagged parent's delegated child and an auxiliary `/compact`
call do not inherit local-trace consent.

Real `RUSTAIN_TUI_BINARY` (80x24, pexpect) with `--record-local-traces`, a benign loopback
Anthropic-wire stub, isolated HOME/config/data, composite tools profile so the real `task` tool
and in-process child runner are wired. Helpers are reused read-only from
`test_story_23_8_trace_capture` (its `_Stub` is swapped per test via monkeypatch; that
module and the harness are not edited).

Delegation: a typed prompt makes the stub call `task` with a distinctive child prompt. The real
child sends that prompt as its own provider request and gets its own reply; the parent continues
with the tool result. The trace store then holds exactly the parent's two spans (direct request
and its tool-result continuation): the child's provider call recorded none. Child usage rows are
neither required nor forbidden (separate open accounting item).

Auxiliary: two typed turns, then the real `/compact` slash command issues a tool-less summary
request. It is served, and the store still holds only the two direct spans.
"""
from contextlib import ExitStack
import json
from pathlib import Path
import queue
import shutil
import tempfile
import threading
import time
import traceback
from urllib.parse import urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import harness
import pytest

import test_story_23_8_trace_capture as base

PARENT_PROMPT = "t238d parent delegation prompt"
CHILD_PROMPT = "T238D-CHILD-DISTINCTIVE-PROMPT"
CHILD_REPLY = "T238D-CHILD-DISTINCTIVE-REPLY"
CONT_REPLY = "T238D-PARENT-CONTINUATION-REPLY"
TURN_ONE, TURN_TWO = "t238d plain turn one", "t238d plain turn two"
REPLY_ONE, REPLY_TWO = "T238D-PLAIN-REPLY-ONE", "T238D-PLAIN-REPLY-TWO"
SUMMARY = "T238D-COMPACTION-SUMMARY"
TITLE_MARKER = "Generate a concise title (under 60 characters)"
CATALOG_MODEL = "claude-sonnet-4-6"
COMPACTION_MARKER = "You are compacting a software-engineering assistant conversation"
TOKENS = {"parent": (11, 13), "child": (21, 23), "continuation": (31, 37),
          "plain1": (51, 53), "plain2": (61, 67)}


def _tool_stream(tokens):
    payload = json.dumps({"description": "t238d synthetic delegation", "prompt": CHILD_PROMPT})
    return b"".join(map(base._event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": tokens[0]}}},
        {"type": "content_block_start", "index": 0,
         "content_block": {"type": "tool_use", "id": "toolu_t238d_task", "name": "task"}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": payload}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": tokens[1]}},
        {"type": "message_stop"},
    ]))


class _Stub:
    """Loopback Anthropic Messages server; classifies each streamed request by its last message."""

    def __init__(self, stack, plan=False, fallback=False, catalog=False):
        # The base fixture's plan/fallback scripted modes are not implemented here: refuse them.
        assert not plan and not fallback, "delegation stub supports neither plan nor fallback mode"
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.requests = []  # {"kind", "last"} in arrival order
        self.compact_served = threading.Event()
        self.catalog = catalog
        self.child_held = threading.Event()  # the child's request is open but has no terminal
        self.child_release = threading.Event()
        self.cont_held = threading.Event()  # the parent continuation is open but has no terminal
        self.release = threading.Event()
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
                    if owner.catalog:
                        # Known model + context window for the default routed model, so the real
                        # compaction budget (70% of the window) keeps the history.
                        if path == "/api.json":
                            self.respond(json.dumps({"anthropic": {"id": "anthropic", "name": "Anthropic", "models": {
                                CATALOG_MODEL: {"id": CATALOG_MODEL, "name": "T238D model", "tool_call": True,
                                                "limit": {"context": 200000, "output": 8192}}}}}).encode())
                        else:
                            self.respond(json.dumps({"data": [{"id": CATALOG_MODEL, "display_name": "T238D model"}],
                                                     "has_more": False}).encode())
                        return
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
                    last = json.dumps((body.get("messages") or [{}])[-1].get("content", ""), ensure_ascii=False)
                    tokens = (5, 5)
                    system = json.dumps(body.get("system", ""), ensure_ascii=False)
                    if TITLE_MARKER in system:
                        # Unrelated auxiliary title generation: served, never counted as a turn.
                        kind, answer = "title", "T238D title"
                    elif COMPACTION_MARKER in system:
                        # The real compaction request: tool-less, its input carries the history.
                        assert not body.get("tools"), "compaction request must offer no tools"
                        kind, answer = "compaction", SUMMARY
                    elif "tool_result" in last:
                        kind, answer, tokens = "continuation", CONT_REPLY, TOKENS["continuation"]
                    elif CHILD_PROMPT in last:
                        kind, answer, tokens = "child", CHILD_REPLY, TOKENS["child"]
                    elif PARENT_PROMPT in last:
                        kind, answer, tokens = "parent", "", TOKENS["parent"]
                    elif TURN_ONE in last:
                        kind, answer, tokens = "plain1", REPLY_ONE, TOKENS["plain1"]
                    elif TURN_TWO in last:
                        kind, answer, tokens = "plain2", REPLY_TWO, TOKENS["plain2"]
                    else:
                        raise AssertionError(f"unexpected request: {last[:200]}")
                    with owner.lock:
                        owner.requests.append({"kind": kind, "last": last})
                    held = kind in ("child", "continuation")
                    stream = (_tool_stream(tokens) if kind == "parent"
                              else base._start_text(answer, tokens[0]) + (b"" if held else base._finish(tokens[1])))
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    self.wfile.write(f"{len(stream):x}\r\n".encode() + stream + b"\r\n")
                    self.wfile.flush()
                    if held:
                        gate, release = ((owner.child_held, owner.child_release) if kind == "child"
                                         else (owner.cont_held, owner.release))
                        gate.set()
                        assert release.wait(90), f"{kind} barrier was never released"
                        tail = base._finish(tokens[1])
                        self.wfile.write(f"{len(tail):x}\r\n".encode() + tail + b"\r\n")
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                    if kind == "compaction":
                        owner.compact_served.set()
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
            self.child_release.set()  # teardown never leaves a held handler behind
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
        with self.lock:  # title generation is unrelated auxiliary traffic, tracked separately
            return [row["kind"] for row in self.requests if row["kind"] != "title"]

    def last_of(self, kind):
        with self.lock:
            return next(row["last"] for row in self.requests if row["kind"] == kind)


def _write_profile(workspace):
    """Composite-tools profile so the real `task` tool and child runner are registered."""
    profiles = Path(workspace) / ".rustain" / "profiles"
    profiles.mkdir(parents=True, exist_ok=True)
    (profiles / "t238d.toml").write_text(
        'name = "t238d"\n'
        'description = "23-8 delegation witness: composite tools adapter."\n'
        'extends = "coding"\n\n[tools]\nadapter = "composite"\n')


def _flagged(monkeypatch, stack, root, data, allowed_tools, catalog=False):
    monkeypatch.setattr(base, "_Stub", lambda stack, plan=False, fallback=False: _Stub(stack, plan, fallback, catalog))
    return base._scenario(monkeypatch, stack, root, data, ["--record-local-traces"],
                          allowed_tools=allowed_tools, extra_env={"RUSTAIN_PROFILE": "t238d"},
                          prepare=_write_profile)


def _assert_spans(spans, expected):
    assert len(spans) == expected, spans
    assert len({span["spanId"] for span in spans}) == expected
    for span in spans:
        assert set(span) == base.SPAN_KEYS and span["outcome"] == "ok", span


def _assert_clean(spans_file, stub):
    blob = spans_file.read_text(encoding="utf-8")
    for forbidden in (PARENT_PROMPT, CHILD_PROMPT, CHILD_REPLY, CONT_REPLY, SUMMARY, base.KEY,
                      stub.origin, "claude", "model"):
        assert forbidden not in blob, forbidden


def test_flagged_parent_task_child_gets_no_span(monkeypatch):
    data = base._fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-deleg-")))
            tui, stub, _workspace = _flagged(monkeypatch, stack, root, data, ["task"])
            trace_dir, usage_dir = data / "traces", data / "usage"
            base._submit(tui, PARENT_PROMPT)
            # Phase 1: the real child's provider request is open and held (no terminal), so its
            # reply cannot have been published. The parent's first span is already on disk.
            base._wait_files(tui, stub.child_held.is_set, "the held child request")
            spans_file = base._wait_files(
                tui, lambda: (f := base._only_session_file(trace_dir)) is not None
                and f.read_bytes().endswith(b"\n") and f, "the parent's first span")
            first_span_bytes = spans_file.read_bytes()
            assert len(first_span_bytes.splitlines()) == 1, first_span_bytes
            assert stub.kinds() == ["parent", "child"], stub.kinds()
            assert CHILD_PROMPT in stub.last_of("child") and PARENT_PROMPT not in stub.last_of("child")
            # Phase 2: release the child; the parent continuation arrives carrying the child's
            # result and is itself held. The store is byte-identical: the child recorded nothing.
            stub.child_release.set()
            base._wait_files(tui, stub.cont_held.is_set, "the held parent continuation")
            assert stub.kinds() == ["parent", "child", "continuation"], stub.kinds()
            assert CHILD_REPLY in stub.last_of("continuation")
            assert spans_file.read_bytes() == first_span_bytes
            # Phase 3: release the continuation: exactly one new span, the first untouched.
            stub.release.set()
            base._wait(tui, lambda s: CONT_REPLY in s, "parent continuation after the child")
            spans_file = base._wait_files(
                tui, lambda: len(spans_file.read_bytes().splitlines()) >= 2 and spans_file,
                "the parent's second span")
            assert spans_file.read_bytes().startswith(first_span_bytes)
            usage_file = usage_dir / spans_file.name
            base._wait_files(
                tui, lambda: usage_file.exists() and {
                    (r["usage"]["tokensIn"], r["usage"]["tokensOut"]) for r in base._jsonl(usage_file)
                } >= {TOKENS["parent"], TOKENS["continuation"]}, "the parent's two usage rows")
            base._wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle after continuation")
            before = spans_file.read_bytes()
            base._shutdown(tui)
            stub.check()

            # Exactly the parent's spans: direct request + tool-result continuation. The child's
            # provider call (a third settled call in this process) recorded nothing.
            assert base._only_session_file(trace_dir) == spans_file
            assert spans_file.read_bytes() == before
            _assert_spans(base._jsonl(spans_file), 2)
            assert sorted(p.name for p in trace_dir.iterdir()) == [spans_file.name]
            _assert_clean(spans_file, stub)
    finally:
        shutil.rmtree(data, ignore_errors=True)


def test_flagged_compact_auxiliary_call_gets_no_span(monkeypatch):
    data = base._fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r238-tui-compact-")))
            tui, stub, _workspace = _flagged(monkeypatch, stack, root, data, [], catalog=True)
            base._submit(tui, TURN_ONE)
            base._wait(tui, lambda s: REPLY_ONE in s, "first plain reply")
            base._submit(tui, TURN_TWO)
            base._wait(tui, lambda s: REPLY_TWO in s, "second plain reply")
            trace_dir = data / "traces"
            spans_file = base._wait_files(
                tui, lambda: (f := base._only_session_file(trace_dir)) is not None
                and len(f.read_bytes().splitlines()) >= 2 and f, "two direct spans")
            usage_file = data / "usage" / spans_file.name
            rows = base._wait_files(
                tui, lambda: usage_file.exists() and len(base._jsonl(usage_file)) >= 2 and base._jsonl(usage_file),
                "the two direct usage rows")
            assert [(r["usage"]["tokensIn"], r["usage"]["tokensOut"]) for r in rows] == [
                TOKENS["plain1"], TOKENS["plain2"]], rows
            base._wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle before /compact")
            before = spans_file.read_bytes()

            # Typed one key at a time (pumping the screen between keys, no sleeps) so the
            # slash autocomplete sees an ordinary command line, then Enter. If the command text
            # is still in the composer (autocomplete took the first Enter), one more Enter.
            for key in "/compact":
                tui.send(key)
                tui.get_screen_text()
            base._wait(tui, lambda s: "/compact" in s, "'/compact' in the composer")
            tui.send("\r")
            second_enter = False
            deadline = time.monotonic() + 60
            while not stub.compact_served.is_set():
                screen = tui.get_screen_text()
                if "/compact" in screen and not second_enter and "Compacting" not in screen:
                    second_enter = True
                    tui.send("\r")
                assert time.monotonic() < deadline, (
                    "no auxiliary compaction request reached the stub; "
                    f"request kinds={stub.kinds()}\nscreen:\n{screen}")
            base._wait(tui, lambda s: "Context compacted" in s, "the real compaction completion notice")
            assert stub.kinds() == ["plain1", "plain2", "compaction"], stub.kinds()
            # The summary input is the history before the kept window: it carries the first turn.
            assert TURN_ONE in stub.last_of("compaction"), "compaction input lacks the retained first turn"
            base._wait(tui, lambda s: not tui._screen.cursor.hidden and "Ready" in s, "idle after /compact")
            base._shutdown(tui)
            stub.check()

            assert base._only_session_file(trace_dir) == spans_file
            assert spans_file.read_bytes() == before
            _assert_spans(base._jsonl(spans_file), 2)
            _assert_clean(spans_file, stub)
    finally:
        shutil.rmtree(data, ignore_errors=True)
