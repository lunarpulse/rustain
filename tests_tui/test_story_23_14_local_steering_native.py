"""23-14: `/steer <text>` steers the live local turn of its own writable tab.

Real `RUSTAIN_TUI_BINARY` through the pexpect harness at 80x24, a loopback Anthropic-wire stub
that records the structure of every model request, isolated HOME/config/data, no paid API. The
provider tool call is a real Bash command blocked on a test-owned FIFO gate (`_Gate`), so the
turn is deterministically "live with an outstanding tool" until the test releases it. Every
ordering below is fixed by that FIFO or by a held stub stream, never by a sleep.

Proven here:
  * `/steer` while the tool runs shows `Steering queued`, leaves the already-issued request
    untouched, and puts the text into the NEXT request of the SAME producer exactly once, as a user
    message after the tool result, with `Steering sent`. An ordinary Send typed in the same window
    stays a fresh, later turn (normal queue) and is not the continuation.
  * No eligible turn (idle/late), a full pending slot, a turn that settles before its next
    provider request, and a cancelled turn never make a request of their own. Idle, late and
    second-tab steers show exactly `No active turn to steer.`, a full slot shows exactly `A
    steering message is already waiting for this turn.`, and an empty `/steer` shows exactly
    `Usage: /steer <text>`; the settled and cancelled cases report `Steering was not sent`.
  * The steering text joins exactly one request; every later ordinary request (the queued Send,
    the post-steer control turn, the positive controls after a discard) carries it zero times.
  * Within the steered turn, a later tool iteration (a second gated Bash call answered by the
    steered continuation) sends a request that carries the steering text zero times, with
    exactly one run and two continuations as requests.
  * A second tab cannot steer the origin tab's producer, and with live turns in both tabs a
    `/steer` in the second tab reaches only its own producer: its continuation carries the text
    once while the first tab's continuation carries none.
  * Every command of a conversation carries its ordinal, across turns and for refusals: a steer
    accepted in a second turn shows `Steering queued (2)` and `Steering sent (2)`, and a repeated
    idle or bare `/steer` in one tab shows `... (2)`; the first occurrence stays unsuffixed.
The lane (`native_nightly`) is assigned by tests_tui/lanes.json, not by a marker in this file.
"""
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import queue
import re
import shutil
import tempfile
import threading
import traceback
from urllib.parse import urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import harness

import test_story_23_8_trace_capture as base
from keys import CTRL_C, CTRL_T
from test_story_6_0a_cancellation import _alive, _chat_focus, _Gate, _ready

TAIL = "T2314-GATE-TAIL"
TAIL_B = "T2314-SECOND-MARK"
STEER_PREFIX = "T2314-STEER-"
STEER_RE = re.compile(r"T2314-STEER-[A-Z0-9]+")
LABEL_RE = re.compile(r"t2314 (\w+)")
CONT_REPLY = "T2314-CONTINUATION-REPLY"
HELD_PARTIAL = "T2314-HELD-PARTIAL-REPLY"
QUEUED_NOTICE = "Steering queued"
SENT_NOTICE = "Steering sent"
NOT_SENT_NOTICE = "Steering was not sent"
NO_TURN_REFUSAL = "No active turn to steer."
SLOT_FULL_REFUSAL = "A steering message is already waiting for this turn."
USAGE_REFUSAL = "Usage: /steer <text>"


def _reply(label):
    return f"T2314-REPLY-{label.upper()}"


def _blocks(body):
    """Flat (role, kind, steer-token) rows of every message block, in wire order."""
    rows = []
    for message in body.get("messages") or []:
        role, content = message.get("role"), message.get("content")
        if isinstance(content, str):
            content = [{"type": "text", "text": content}]
        for block in content or []:
            kind = block.get("type")
            if kind == "text":
                found = STEER_RE.findall(block.get("text", ""))
                rows.append([role, "steer" if found else "text", found[0] if found else None])
            else:
                rows.append([role, kind, None])
    return rows


def _last_tail(body):
    """The gate tail printed by the newest tool result, read from tool_result blocks only."""
    found = None
    for message in body.get("messages") or []:
        content = message.get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if block.get("type") != "tool_result":
                continue
            dumped = json.dumps(block, ensure_ascii=False)
            for tail in (TAIL, TAIL_B):
                if tail in dumped:
                    found = tail
    return found


def _last_label(body):
    messages = body.get("messages") or []
    if not messages or messages[-1].get("role") != "user":
        return None
    content = messages[-1].get("content")
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    for block in content or []:
        if block.get("type") == "text":
            found = LABEL_RE.search(block.get("text", ""))
            if found:
                return found.group(1)
    return None


class _Stub:
    """Loopback Anthropic Messages server that records each model request's block structure.

    A user prompt `t2314 <label> ...` selects the reply: a label in `commands` (`run`, `other`)
    answers with that gated Bash call, `held` streams a partial reply held at a barrier. A request
    whose last user message carries no label (the tool-result continuation, with or without
    steering) is the continuation; `tail` names the gate whose output its newest tool result holds,
    and with `chain` set the continuation after the first gate answers with a second Bash call.
    """

    def __init__(self, stack):
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.rows = []
        self.aux = []
        self.commands = {}
        self.chain = None
        self.gate_b = None
        self.hold_cont = False
        self.cont_held, self.cont_release = threading.Event(), threading.Event()
        self.held, self.held_release = threading.Event(), threading.Event()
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
                    if not body.get("tools"):
                        with owner.lock:
                            owner.aux.append({
                                "kind": "aux",
                                "raw_steer": json.dumps(body, ensure_ascii=False).count(STEER_PREFIX),
                                "system_steer": json.dumps(body.get("system", ""), ensure_ascii=False).count(STEER_PREFIX),
                            })
                    if "stream" not in body and body.get("max_tokens") == 1:
                        self.respond(b'{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],'
                                     b'"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}')
                        return
                    gate_event = gate_release = None
                    if not body.get("tools"):
                        kind, stream_head, stream_tail = "aux", base._start_text("T2314 aux"), base._finish()
                    else:
                        label = _last_label(body)
                        tail = _last_tail(body)
                        kind = label or "continuation"
                        raw = json.dumps(body, ensure_ascii=False)
                        with owner.lock:
                            owner.rows.append({
                                "kind": kind,
                                "tail": tail,
                                "blocks": _blocks(body),
                                "raw_steer": raw.count(STEER_PREFIX),
                                "system_steer": json.dumps(body.get("system", ""), ensure_ascii=False).count(STEER_PREFIX),
                            })
                        if kind in owner.commands:
                            stream_head, stream_tail = base._bash_stream(owner.commands[kind], (5, 5)), b""
                        elif kind == "continuation" and owner.chain is not None and tail == TAIL:
                            stream_head = base._bash_stream(owner.chain, (5, 5)).replace(
                                b"toolu_t238_bash", b"toolu_t2314_bash_2")
                            stream_tail = b""
                        elif kind == "continuation":
                            stream_head, stream_tail = base._start_text(CONT_REPLY), base._finish()
                            if owner.hold_cont:
                                gate_event, gate_release = owner.cont_held, owner.cont_release
                        elif kind == "held":
                            stream_head, stream_tail = base._start_text(HELD_PARTIAL), base._finish()
                            gate_event, gate_release = owner.held, owner.held_release
                        else:
                            stream_head, stream_tail = base._start_text(_reply(kind)), base._finish()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    self.wfile.write(f"{len(stream_head):x}\r\n".encode() + stream_head + b"\r\n")
                    self.wfile.flush()
                    if gate_event is not None:
                        gate_event.set()
                        assert gate_release.wait(90), f"{kind} barrier was never released"
                    if stream_tail:
                        self.wfile.write(f"{len(stream_tail):x}\r\n".encode() + stream_tail + b"\r\n")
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
            self.cont_release.set()
            self.held_release.set()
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
            return [row["kind"] for row in self.rows]

    def assert_no_aux_steer(self):
        """No tool-free request (the auxiliary and probe POSTs) ever carried steering text."""
        with self.lock:
            leaked = [row for row in self.aux if row["raw_steer"] or row["system_steer"]]
        assert not leaked, f"steering text reached a tool-free request: {leaked}"

    def row(self, index):
        with self.lock:
            return json.loads(json.dumps(self.rows[index]))


@contextmanager
def _leg(monkeypatch, hold_cont=False, second_gate=False):
    """One real-binary 80x24 leg with a gated Bash tool; yields (tui, stub, gate).

    `second_gate` adds a second workspace gate with its own tail as `stub.gate_b`.
    """
    data = base._fresh_data()
    try:
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r2314-tui-")))
            made = []

            def prepare(workspace):
                made.append(_Gate(workspace / "gate", TAIL))
                if second_gate:
                    made.append(_Gate(workspace / "gate-b", TAIL_B))

            monkeypatch.setattr(base, "_Stub", lambda stack, plan=False, fallback=False: _Stub(stack))
            tui, stub, _workspace = base._scenario(
                monkeypatch, stack, root, data, [], allowed_tools=["Bash"], prepare=prepare)
            gate = made[0]
            for made_gate in made:
                stack.callback(made_gate.close)
            stub.commands["run"] = gate.command
            stub.gate_b = made[1] if second_gate else None
            stub.hold_cont = hold_cont
            yield tui, stub, gate
            stub.check()
            stub.assert_no_aux_steer()
    finally:
        shutil.rmtree(data, ignore_errors=True)


def _start_run(tui, stub, gate, label="run"):
    """Submit a gated Bash prompt and wait until the real shell is blocked on the FIFO."""
    base._submit(tui, f"t2314 {label}")
    base._wait_files(tui, lambda: gate.read_pid() is not None, "the Bash shell's started marker")
    assert _alive(gate.pid) and not gate.completed.exists()
    assert stub.kinds()[-1] == label, stub.kinds()


def _type_command(tui, line):
    tui.send(line)
    base._wait(tui, lambda screen: line in screen, f"typed {line!r}")
    tui.send("\r")


def _assert_body_free(screen, token):
    for row in screen.split("\n"):
        if "Steering" in row or "steer" in row.lower():
            assert token not in row, f"steering text leaked into a notice row:\n{row}"


def _steer_queued(tui, token):
    _type_command(tui, f"/steer {token}")
    screen = base._wait(tui, lambda s: QUEUED_NOTICE in s, "the queued notice")
    _assert_body_free(screen, token)
    # The notice is transient: later waits must not be satisfied by this one.
    base._wait(tui, lambda s: QUEUED_NOTICE not in s, "the queued notice to clear")


def _unattributed(screen, text):
    """A visible row whose toast carries `text` directly after its severity word.

    At 80 columns a toast is one borderless row `<Severity> [<title> ]<text>`; another
    conversation's toast inserts its `[title] ` between the word and the text.
    """
    pattern = re.compile(rf"\b(?:Info|Success|Warning|Error) {re.escape(text)}")
    return any(pattern.search(row) for row in screen.split("\n"))


def _steer_refused(tui, token, expected, attributed=False):
    """A nonfatal, body-free refusal with the specific reason; never a queued notice.

    `attributed` requires the refusal toast of the ACTIVE conversation (no `[title] ` prefix), so
    another tab's still-visible refusal cannot satisfy the wait.
    """
    line = f"/steer {token}"
    _type_command(tui, line)
    screen = base._wait(
        tui,
        lambda s: line not in s and (_unattributed(s, expected) if attributed else expected in s),
        "the refusal notice",
    )
    assert QUEUED_NOTICE not in screen, screen
    _assert_body_free(screen, token)
    assert tui.child.isalive(), "TUI exited on a refusal"
    return screen


def _wait_both(tui, text, event, label):
    """Sticky wait for a transient notice AND a stub event, whichever comes first."""
    seen = {"text": False, "event": False}

    def step(screen):
        seen["text"] = seen["text"] or text in screen
        seen["event"] = seen["event"] or event.is_set()
        return seen["text"] and seen["event"]

    base._wait(tui, step, label)


def _steers(row):
    return [block for block in row["blocks"] if block[1] == "steer"]


def _assert_steered_once(row, token):
    """Exactly one user steering block, after the tool result, and nowhere else in the request."""
    steers = _steers(row)
    assert [block[2] for block in steers] == [token], row
    assert steers[0][0] == "user", row
    assert row["raw_steer"] == 1 and row["system_steer"] == 0, row
    results = [i for i, block in enumerate(row["blocks"]) if block[1] == "tool_result"]
    at = row["blocks"].index(steers[0])
    assert results and max(results) < at, row


def _assert_unsteered(row):
    assert row["raw_steer"] == 0 and not _steers(row), row


def test_steer_joins_next_request_after_tool_result_once_and_send_stays_a_fresh_turn(monkeypatch):
    token = STEER_PREFIX + "A"
    with _leg(monkeypatch, hold_cont=True) as (tui, stub, gate):
        _start_run(tui, stub, gate)
        first_before = json.dumps(stub.row(0), sort_keys=True)
        _assert_unsteered(stub.row(0))

        _steer_queued(tui, token)
        # Ordinary Send in the same window is the normal next-turn queue, not steering.
        base._submit(tui, "t2314 queued")
        # The issued request is untouched and nothing else has been requested: the tool is live.
        assert stub.kinds() == ["run"], stub.kinds()
        assert not gate.completed.exists() and _alive(gate.pid)

        gate.release()
        _wait_both(tui, SENT_NOTICE, stub.cont_held, "the admitted notice and the held continuation")
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        assert json.dumps(stub.row(0), sort_keys=True) == first_before
        _assert_steered_once(stub.row(1), token)

        # The ordinary Send is still queued behind the held continuation; it becomes its own turn.
        stub.cont_release.set()
        base._wait(tui, lambda s: _reply("queued") in s and _ready(s), "the queued ordinary turn")
        assert stub.kinds() == ["run", "continuation", "queued"], stub.kinds()
        queued = stub.row(2)
        _assert_unsteered(queued)
        assert queued["system_steer"] == 0, queued
        assert queued["blocks"][-1][:2] == ["user", "text"], queued
        assert not any(block[1] == "tool_result" for block in queued["blocks"][-1:]), queued
        tui.check_server()


def test_steer_text_is_never_sent_twice(monkeypatch):
    token = STEER_PREFIX + "ONCE"
    with _leg(monkeypatch) as (tui, stub, gate):
        _start_run(tui, stub, gate)
        _steer_queued(tui, token)
        gate.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "the steered continuation")
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        _assert_steered_once(stub.row(1), token)
        # Positive control: the steering text joined exactly one request (the continuation) and
        # is absent from every later request; the slot was consumed and nothing replays it.
        base._submit(tui, "t2314 after")
        base._wait(tui, lambda s: _reply("after") in s and _ready(s), "the control turn")
        assert stub.kinds() == ["run", "continuation", "after"], stub.kinds()
        after = stub.row(2)
        assert after["blocks"][-1][:2] == ["user", "text"], after
        _assert_unsteered(after)


def test_idle_late_steer_is_refused_and_starts_no_request(monkeypatch):
    token = STEER_PREFIX + "IDLE"
    with _leg(monkeypatch) as (tui, stub, gate):
        # Identical notices coalesce per conversation, so the idle and late refusals live in
        # different tabs and each wait can only be satisfied by its own tab's notice.
        base._submit(tui, "t2314 plain")
        base._wait(tui, lambda s: _reply("plain") in s and _ready(s), "the settled plain turn")
        tui.send(CTRL_T)
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "a fresh tab 2")
        _chat_focus(tui)
        tui.send("2")
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "tab 2 selected")
        tui.send("i")
        # Idle: tab 2 never had a turn.
        _steer_refused(tui, token, NO_TURN_REFUSAL)
        assert stub.kinds() == ["plain"], stub.kinds()
        _chat_focus(tui)
        tui.send("1")
        base._wait(tui, lambda s: _reply("plain") in s and "Welcome to Rustain" not in s, "tab 1 selected")
        tui.send("i")
        # Late: tab 1's turn settled before the command.
        _steer_refused(tui, token, NO_TURN_REFUSAL, attributed=True)
        base._submit(tui, "t2314 after")
        base._wait(tui, lambda s: _reply("after") in s and _ready(s), "the control turn")
        assert stub.kinds() == ["plain", "after"], stub.kinds()
        _assert_unsteered(stub.row(1))


def test_empty_steer_is_refused_without_a_request(monkeypatch):
    with _leg(monkeypatch) as (tui, stub, gate):
        _start_run(tui, stub, gate)
        _type_command(tui, "/steer")
        second_enter = []

        def refused(screen):
            if USAGE_REFUSAL in screen:
                return True
            # The slash autocomplete takes the first Enter for an exact bare command and leaves
            # it in the composer: submit it with exactly one more Enter.
            if "/steer" in screen and not second_enter:
                second_enter.append(True)
                tui.send("\r")
            return False

        screen = base._wait(tui, refused, "the empty-text refusal")
        assert QUEUED_NOTICE not in screen, screen
        assert stub.kinds() == ["run"], stub.kinds()
        gate.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "the unsteered continuation")
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        _assert_unsteered(stub.row(1))


def test_full_slot_refuses_second_steer_and_keeps_the_first(monkeypatch):
    first, second = STEER_PREFIX + "FIRST", STEER_PREFIX + "SECOND"
    with _leg(monkeypatch) as (tui, stub, gate):
        _start_run(tui, stub, gate)
        _steer_queued(tui, first)
        # The queued first command was this conversation's first; the refusal is its second.
        _steer_refused(tui, second, f"{SLOT_FULL_REFUSAL} (2)")
        assert stub.kinds() == ["run"], stub.kinds()
        gate.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "the continuation")
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        row = stub.row(1)
        _assert_steered_once(row, first)
        assert second not in json.dumps(row), row


def test_cancel_before_next_request_discards_steering_and_sends_nothing(monkeypatch):
    token = STEER_PREFIX + "CANCEL"
    with _leg(monkeypatch) as (tui, stub, gate):
        _start_run(tui, stub, gate)
        pid = gate.pid
        _steer_queued(tui, token)
        tui.send(CTRL_C)
        base._wait(tui, lambda s: NOT_SENT_NOTICE in s, "the not-sent notice")
        screen = tui.get_screen_text()
        _assert_body_free(screen, token)
        base._wait_files(tui, lambda: not _alive(pid), "the cancelled Bash shell to be reaped")
        base._wait(tui, _ready, "the cancelled turn to settle")
        assert not gate.completed.exists()
        gate.release()  # nothing is left to read it; the cancelled turn must stay cancelled
        assert stub.kinds() == ["run"], stub.kinds()
        # Positive control: a fresh ordinary turn in the same tab works and never carries the text.
        base._submit(tui, "t2314 after")
        base._wait(tui, lambda s: _reply("after") in s and _ready(s), "the control turn")
        assert stub.kinds() == ["run", "after"], stub.kinds()
        _assert_unsteered(stub.row(1))


def test_turn_settling_before_a_next_request_reports_not_sent(monkeypatch):
    token = STEER_PREFIX + "SETTLE"
    with _leg(monkeypatch) as (tui, stub, gate):
        base._submit(tui, "t2314 held")
        base._wait_files(tui, stub.held.is_set, "the held model stream")
        _steer_queued(tui, token)
        assert stub.kinds() == ["held"], stub.kinds()
        stub.held_release.set()
        base._wait(tui, lambda s: NOT_SENT_NOTICE in s, "the not-sent notice")
        base._wait(tui, _ready, "the settled turn")
        base._submit(tui, "t2314 after")
        base._wait(tui, lambda s: _reply("after") in s and _ready(s), "the control turn")
        assert stub.kinds() == ["held", "after"], stub.kinds()
        _assert_unsteered(stub.row(0))
        _assert_unsteered(stub.row(1))


def test_second_tab_cannot_steer_the_origin_producer(monkeypatch):
    token = STEER_PREFIX + "TAB2"
    with _leg(monkeypatch) as (tui, stub, gate):
        # Seed a reply so a second tab can be opened without cancelling a live turn.
        base._submit(tui, "t2314 seed")
        base._wait(tui, lambda s: _reply("seed") in s and _ready(s), "the seed turn")
        tui.send(CTRL_T)
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "a fresh tab 2")
        _chat_focus(tui)
        tui.send("1")
        base._wait(tui, lambda s: _reply("seed") in s and "Welcome to Rustain" not in s, "tab 1 selected")
        tui.send("i")

        _start_run(tui, stub, gate)
        _chat_focus(tui)
        tui.send("2")
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "tab 2 selected while tab 1 runs")
        tui.send("i")
        _steer_refused(tui, token, NO_TURN_REFUSAL)
        assert stub.kinds() == ["seed", "run"], stub.kinds()
        assert _alive(gate.pid) and not gate.completed.exists()

        # Back on the origin tab the producer is still live, and it never received tab 2's text.
        _chat_focus(tui)
        tui.send("1")
        base._wait(tui, lambda s: "t2314 run" in s and "Welcome to Rustain" not in s, "tab 1 re-selected")
        gate.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "the origin continuation")
        assert stub.kinds() == ["seed", "run", "continuation"], stub.kinds()
        _assert_unsteered(stub.row(2))


def test_steer_text_is_absent_from_a_later_tool_iteration_of_the_same_turn(monkeypatch):
    token = STEER_PREFIX + "LOOP"
    with _leg(monkeypatch, second_gate=True) as (tui, stub, gate):
        gate_b = stub.gate_b
        stub.chain = gate_b.command
        _start_run(tui, stub, gate)
        first_before = json.dumps(stub.row(0), sort_keys=True)
        _steer_queued(tui, token)

        gate.release()
        base._wait_files(tui, lambda: gate_b.read_pid() is not None, "the second iteration's shell marker")
        assert _alive(gate_b.pid) and not gate_b.completed.exists()
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        assert json.dumps(stub.row(0), sort_keys=True) == first_before
        steered = stub.row(1)
        _assert_steered_once(steered, token)
        assert steered["tail"] == TAIL, steered

        gate_b.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "the final reply of the same turn")
        assert stub.kinds() == ["run", "continuation", "continuation"], stub.kinds()
        later = stub.row(2)
        _assert_unsteered(later)
        assert later["system_steer"] == 0, later
        assert later["tail"] == TAIL_B, later
        assert [block[1] for block in later["blocks"]].count("tool_result") == 2, later
        assert stub.row(1) == steered
        tui.check_server()


def test_second_steer_of_a_turn_is_acknowledged_with_its_ordinal(monkeypatch):
    first, second = STEER_PREFIX + "ONE", STEER_PREFIX + "TWO"
    with _leg(monkeypatch, second_gate=True) as (tui, stub, gate):
        gate_b = stub.gate_b
        stub.chain = gate_b.command
        _start_run(tui, stub, gate)
        _steer_queued(tui, first)

        gate.release()
        base._wait_files(tui, lambda: gate_b.read_pid() is not None, "the second iteration's shell marker")
        assert _alive(gate_b.pid) and not gate_b.completed.exists()
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        _assert_steered_once(stub.row(1), first)

        # The ordinal form is the only proof the second steering was acknowledged at all.
        _type_command(tui, f"/steer {second}")
        screen = base._wait(tui, lambda s: f"{QUEUED_NOTICE} (2)" in s, "the second queued notice")
        _assert_body_free(screen, second)

        gate_b.release()
        seen = {"sent": False}

        def settled(s):
            seen["sent"] = seen["sent"] or f"{SENT_NOTICE} (2)" in s
            return seen["sent"] and CONT_REPLY in s and _ready(s)

        base._wait(tui, settled, "the second sent notice and the final reply")
        assert stub.kinds() == ["run", "continuation", "continuation"], stub.kinds()
        _assert_steered_once(stub.row(1), first)
        _assert_steered_once(stub.row(2), second)
        assert stub.row(2)["tail"] == TAIL_B, stub.row(2)
        tui.check_server()


def test_second_tab_steers_only_its_own_live_producer(monkeypatch):
    token = STEER_PREFIX + "TAB2OWN"
    with _leg(monkeypatch, second_gate=True) as (tui, stub, gate):
        gate_b = stub.gate_b
        stub.commands["other"] = gate_b.command
        base._submit(tui, "t2314 seed")
        base._wait(tui, lambda s: _reply("seed") in s and _ready(s), "the seed turn")
        tui.send(CTRL_T)
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "a fresh tab 2")
        _chat_focus(tui)
        tui.send("1")
        base._wait(tui, lambda s: _reply("seed") in s and "Welcome to Rustain" not in s, "tab 1 selected")
        tui.send("i")
        _start_run(tui, stub, gate)

        _chat_focus(tui)
        tui.send("2")
        base._wait(tui, lambda s: "Welcome to Rustain" in s, "tab 2 selected while tab 1 runs")
        tui.send("i")
        _start_run(tui, stub, gate_b, "other")
        assert stub.kinds() == ["seed", "run", "other"], stub.kinds()

        _steer_queued(tui, token)
        gate_b.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "tab 2's steered continuation")
        assert stub.kinds() == ["seed", "run", "other", "continuation"], stub.kinds()
        tab2 = stub.row(3)
        _assert_steered_once(tab2, token)
        assert tab2["tail"] == TAIL_B, tab2
        assert _alive(gate.pid) and not gate.completed.exists()

        _chat_focus(tui)
        tui.send("1")
        base._wait(tui, lambda s: "t2314 run" in s and "Welcome to Rustain" not in s, "tab 1 re-selected")
        gate.release()
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s) and "t2314 run" in s, "tab 1's continuation")
        assert stub.kinds() == ["seed", "run", "other", "continuation", "continuation"], stub.kinds()
        tab1 = stub.row(4)
        assert tab1["tail"] == TAIL, tab1
        _assert_unsteered(tab1)
        assert tab1["system_steer"] == 0, tab1
        for index in (0, 1, 2):
            _assert_unsteered(stub.row(index))
        tui.check_server()


def _sticky_wait(tui, seen, label):
    """Wait until every key of `seen` has been observed on some screen; `seen` maps text->bool."""

    def step(screen):
        for text in seen:
            seen[text] = seen[text] or text in screen
        return all(seen.values())

    base._wait(tui, step, label)


def test_second_turn_steer_of_a_conversation_is_acknowledged_with_its_ordinal(monkeypatch):
    first, second = STEER_PREFIX + "TURN1", STEER_PREFIX + "TURN2"
    with _leg(monkeypatch, second_gate=True) as (tui, stub, gate):
        gate_b = stub.gate_b
        stub.commands["other"] = gate_b.command
        # Turn 1: the conversation's first command keeps the unsuffixed texts.
        _start_run(tui, stub, gate)
        _type_command(tui, f"/steer {first}")
        screen = base._wait(tui, lambda s: _unattributed(s, QUEUED_NOTICE), "the first queued toast")
        assert f"{QUEUED_NOTICE} (" not in screen, screen
        _assert_body_free(screen, first)
        base._wait(tui, lambda s: QUEUED_NOTICE not in s, "the first queued toast to clear")
        gate.release()
        sent = {}

        def first_sent(s):
            if SENT_NOTICE in s:
                sent["screen"] = s
            return "screen" in sent and _unattributed(sent["screen"], SENT_NOTICE)

        base._wait(tui, first_sent, "the first sent toast")
        assert f"{SENT_NOTICE} (" not in sent["screen"], sent["screen"]
        base._wait(tui, lambda s: CONT_REPLY in s and _ready(s), "turn 1 settled")
        base._wait(tui, lambda s: SENT_NOTICE not in s, "the first sent toast to clear")
        assert stub.kinds() == ["run", "continuation"], stub.kinds()
        _assert_steered_once(stub.row(1), first)

        # Turn 2 of the SAME conversation: a new producer, a new command, the next ordinal.
        _start_run(tui, stub, gate_b, "other")
        _type_command(tui, f"/steer {second}")
        screen = base._wait(
            tui, lambda s: _unattributed(s, f"{QUEUED_NOTICE} (2)"), "the second turn's queued toast")
        _assert_body_free(screen, second)
        gate_b.release()
        seen = {f"{SENT_NOTICE} (2)": False}
        _sticky_wait(tui, seen, "the second turn's sent toast")
        base._wait(tui, lambda s: len(stub.kinds()) == 4 and _ready(s), "turn 2 settled")
        assert stub.kinds() == ["run", "continuation", "other", "continuation"], stub.kinds()
        _assert_steered_once(stub.row(3), second)
        assert stub.row(3)["tail"] == TAIL_B, stub.row(3)
        _assert_unsteered(stub.row(2))
        tui.check_server()


def test_repeated_idle_refusal_in_a_tab_shows_its_ordinal(monkeypatch):
    with _leg(monkeypatch) as (tui, stub, gate):
        screen = _steer_refused(tui, STEER_PREFIX + "IDLE1", NO_TURN_REFUSAL, attributed=True)
        assert f"{NO_TURN_REFUSAL} (" not in screen, screen
        base._wait(tui, lambda s: NO_TURN_REFUSAL not in s, "the first refusal to clear")
        # The identical refusal in the same tab would be coalesced without its ordinal.
        _steer_refused(tui, STEER_PREFIX + "IDLE2", f"{NO_TURN_REFUSAL} (2)", attributed=True)
        assert stub.kinds() == [], stub.kinds()


def test_repeated_bare_steer_shows_its_ordinal(monkeypatch):
    with _leg(monkeypatch) as (tui, stub, gate):

        def bare_steer(expected):
            _type_command(tui, "/steer")
            second_enter = []

            def refused(screen):
                if _unattributed(screen, expected):
                    return True
                # The slash autocomplete takes the first Enter for an exact bare command: submit
                # it with exactly one more Enter.
                if "/steer" in screen and not second_enter:
                    second_enter.append(True)
                    tui.send("\r")
                return False

            return base._wait(tui, refused, f"the {expected!r} toast")

        screen = bare_steer(USAGE_REFUSAL)
        assert f"{USAGE_REFUSAL} (" not in screen, screen
        base._wait(tui, lambda s: USAGE_REFUSAL not in s, "the first usage toast to clear")
        bare_steer(f"{USAGE_REFUSAL} (2)")
        assert QUEUED_NOTICE not in tui.get_screen_text()
        assert stub.kinds() == [], stub.kinds()
