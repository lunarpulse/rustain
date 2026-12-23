"""Exercise real subagent dispatch, the active roster, and the PlanCard."""

from __future__ import annotations

import contextlib
import json
import os
import re
import shlex
import stat
import threading
import time
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

import pytest

import harness
from conftest import _write_subagent_profile
from decision_frame_helpers import decision_frame, rows
from fixtures.agents import write_custom_agent
from fixtures.scene_provider import SceneStub, _is_title_call, _last_user
from keys import CTRL_X, ENTER, ESC


pytestmark = [
    pytest.mark.subagent,
]


# ── Deterministic keeper: plan card legs → real `task` dispatch → live Agents roster ─────────
#
# One native 80x24 session, one loopback scripted provider. The scene is only the model's side
# of the wire (its tool calls and prose); what the binary sent, painted and executed is the
# evidence: the request bodies seen by the loopback forwarder, the scene request log, and the
# painted frames. The forwarder in front of the scene provider holds the CHILD's provider
# request (and nothing else) until the test releases it, so the roster can be read while the
# child is genuinely running. Every wait is a structural screen/flag predicate with a bound.

PERSONA = "scene-task-subagent"
USAGE = {"input_tokens": 12, "output_tokens": 6}
PROMPT = "Plan the delegated lookup, then run it."
DRAFT_TITLE = "Discarded draft"
DRAFT_TASK = "Draft only"
PLAN_TITLE = "Delegated lookup"
TASK_ONE = "Gather inputs"
TASK_TWO = "Report outcome"
EDITED_TITLE = "Edited lookup"
EDITED_TASK_ONE = "Gather edited inputs"
CHILD_PROMPT = "Reply with the single word CHILD-PONG-7305 and nothing else."
CHILD_REPLY = "CHILD-PONG-7305"
PARENT_REPLY = "Delegation finished: the subagent answered CHILD-PONG-7305."
TASK_TWO_REPLY = "Outcome reported."
TASK_TWO_MARKER = "T2-OUT-7305"
BASH_CALL_ID = "toolu_bash_two"
PLAN_PROPOSED = "Plan proposed for user approval."
REJECTION_FEEDBACK = "Plan rejected by user. Please revise the approach"
REJECTION_NOTICE = "Plan rejected. You can provide feedback or try a different approach."
TASK_CALL_ID = "toolu_task_one"
PLAN_RAIL = ("[y] Approve", "[e] Edit", "[n] Reject", "[Esc] Later")
LIST_RAIL = "[Enter] Open  [Esc] Back  [Up/Down] Select"
CUE = "Needs you (1) ^X q"
HUB_TITLE = "Mission Control · Agents"


class _HoldingProxy:
    """Loopback forwarder in front of the scene provider.

    Every request is forwarded unchanged. Scene-turn bodies are kept, in arrival order, and the
    first one whose last user text carries ``hold_text`` (the child's own prompt) is held until
    ``release`` is set, for at most ``limit`` seconds. A hold that expires is an error, never a
    silent pass-through.
    """

    def __init__(self, upstream: str, hold_text: str, limit: float = 90.0):
        self._upstream = urlsplit(upstream)
        self._hold_text = hold_text
        self._limit = limit
        self._lock = threading.Lock()
        self.bodies: list[dict] = []
        self.held_body: dict | None = None
        self.errors: list[str] = []
        self.arrived = threading.Event()
        self.release = threading.Event()
        self.url = ""
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, fmt, *args):
                """Silence the stdlib access log."""

            def _forward(self):
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length) if length else b""
                try:
                    if proxy._observe(self.command, self.path, raw) is False:
                        self.send_error(504, "child hold expired")
                        return
                    conn = HTTPConnection(proxy._upstream.hostname, proxy._upstream.port, timeout=120)
                    skipped = {"host", "content-length", "connection", "accept-encoding"}
                    headers = {k: v for k, v in self.headers.items() if k.lower() not in skipped}
                    conn.request(self.command, self.path, body=raw or None, headers=headers)
                    response = conn.getresponse()
                    data = response.read()
                    conn.close()
                    self.send_response(response.status)
                    self.send_header("content-type", response.getheader("content-type") or "application/octet-stream")
                    self.end_headers()
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    proxy.errors.append(f"client vanished on {self.command} {self.path}")
                except Exception as error:  # surfaced by the test's final assertion
                    proxy.errors.append(f"{self.command} {self.path}: {error!r}")
                    self.close_connection = True

            do_GET = _forward
            do_POST = _forward

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, kwargs={"poll_interval": 0.1},
                                        daemon=True)

    def _observe(self, method: str, path: str, raw: bytes):
        """Record a scene-turn body; hold the child's first request. False = hold expired."""
        if method != "POST" or path != "/v1/messages":
            return True
        try:
            body = json.loads(raw)
        except ValueError:
            return True
        if not isinstance(body, dict) or "stream" not in body or _is_title_call(body):
            return True
        with self._lock:
            self.bodies.append(body)
            hold = self.held_body is None and self._hold_text in _last_user(body)[0]
            if hold:
                self.held_body = body
        if hold:
            self.arrived.set()
            if not self.release.wait(self._limit):
                self.errors.append("the child's provider hold expired before the test released it")
                return False
        return True

    def __enter__(self):
        self._thread.start()
        self.url = f"http://127.0.0.1:{self._server.server_address[1]}"
        return self

    def __exit__(self, *exc):
        self.release.set()
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


def _turn(expect, *content, stop="end_turn"):
    return {"expect": expect, "content": list(content), "stop_reason": stop, "usage": USAGE}


def _text(text):
    return {"type": "text", "text": text}


def _call(name, call_id, **payload):
    return {"type": "tool_use", "name": name, "id": call_id, "input": payload}


def _plan_scene(path):
    marker = path.parent / "ws" / "task-two.txt"
    plan_tasks = [{"title": TASK_ONE}, {"title": TASK_TWO}]
    turns = [
        # 1-2: a first plan, proposed and left waiting for the operator.
        _turn(PROMPT, _call("propose_plan", "toolu_plan_draft", title=DRAFT_TITLE,
                            tasks=[{"title": DRAFT_TASK}], estimated_tool_calls=1, estimated_seconds=5),
              stop="tool_use"),
        _turn(PLAN_PROPOSED, _text("The draft plan waits for your decision.")),
        # 3-4: the product's own rejection feedback turn; the model revises with the real plan.
        _turn(REJECTION_FEEDBACK, _call("propose_plan", "toolu_plan_real", title=PLAN_TITLE, tasks=plan_tasks,
                                        estimated_tool_calls=3, estimated_seconds=20), stop="tool_use"),
        _turn(PLAN_PROPOSED, _text("The revised plan waits for your decision.")),
        # 5: the approved plan's first task turn calls `task` for the configured agent.
        _turn(f"Now executing task 1: {EDITED_TASK_ONE}.",
              _call("task", TASK_CALL_ID, description="Echo one word", prompt=CHILD_PROMPT,
                    subagent_type="echo-agent"), stop="tool_use"),
        # 6: the child's own provider request (held), then 7: the parent consumes its result.
        _turn(CHILD_PROMPT, _text(CHILD_REPLY)),
        _turn(CHILD_REPLY, _text(PARENT_REPLY)),
        # 8: the second task turn closes the plan.
        # 8-9: the second task runs one real harmless Bash command, then reports its output.
        _turn(f"Now executing task 2: {TASK_TWO}.",
              _call("Bash", BASH_CALL_ID,
                    command=f"printf %s {TASK_TWO_MARKER} > {shlex.quote(str(marker))} && cat {shlex.quote(str(marker))}"),
              stop="tool_use"),
        _turn(TASK_TWO_MARKER, _text(TASK_TWO_REPLY)),
    ]
    path.write_text(json.dumps({"scene": "task-tool-dispatches-subagent", "personas": {PERSONA: {"turns": turns}}}))


def _stable(tui, observe, label, quiet=0.8, timeout=20.0):
    """Wait until ``observe(screen)`` holds on a screen that then stays unchanged for ``quiet`` seconds
    (decision frames ignore keys for 500 ms after their first paint); bounded, paced by the PTY read."""
    deadline = time.monotonic() + timeout
    seen, since = None, 0.0
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        if not observe(screen):
            seen = None
        elif screen != seen:
            seen, since = screen, now
        elif now - since >= quiet:
            return screen
        assert now < deadline, f"Timed out waiting for a stable {label}:\n{screen}"


def _plan_frame(title):
    """The complete ``Decision: Plan card`` sheet for ``title``: its content rows, or None."""
    return lambda screen: decision_frame(screen, "Plan card", PLAN_RAIL, crumb_title=f"Plan card {title}")


def _stage_card(screen, title, tasks, status):
    """The Stage's inline card at 80 columns: double border, header, numbered tasks and status row."""
    lines = screen.split("\n")

    def inside(pattern):
        return any("║" in line and re.search(pattern, line) for line in lines)

    return (any(re.search(r"╔═+╗", line) for line in lines) and any(re.search(r"╚═+╝", line) for line in lines)
            and inside(re.escape(f"Plan: {title}"))
            and all(inside(rf"{number}\. {re.escape(task)}") for number, task in enumerate(tasks, start=1))
            and inside(re.escape(status)))


def _defer_to_chip(tui, title):
    """Leave the plan decision waiting as the ``Needs you (1)`` chip (Esc = Later when its frame opened)."""
    observe = _plan_frame(title)
    screen = tui.wait_until(lambda s: bool(observe(s)) or CUE in s, f"the {title!r} plan frame or its chip",
                            timeout=20)
    if observe(screen):
        _stable(tui, observe, f"the {title!r} plan frame")
        tui.send(ESC)
    return tui.wait_until(lambda s: CUE in s and "Decision:" not in s, "the deferred plan chip", timeout=15)


def _reach_frame(tui, title):
    """The settled plan frame for ``title`` - opened by the product, or from the Needs-you list when the
    plan arrived inside the post-keystroke window and waits as the chip. Returns its content rows."""
    observe = _plan_frame(title)
    screen = tui.wait_until(lambda s: bool(observe(s)) or CUE in s, f"the {title!r} plan frame or its chip",
                            timeout=20)
    if not observe(screen):
        tui.send(CTRL_X + "q")
        _stable(tui, lambda s: LIST_RAIL in s, "the Needs-you list")
        tui.send(ENTER)
    return observe(_stable(tui, observe, f"the {title!r} plan frame"))


def _leader_menu_open(screen):
    return any(line.strip().startswith("┌") and "Ctrl+X" in line for line in screen.split("\n"))


def _open_agents_hub(tui):
    tui.send(CTRL_X)
    tui.wait_until(_leader_menu_open, "the Ctrl+X leader menu", timeout=15)
    tui.send("s")
    return tui.wait_until(lambda s: HUB_TITLE in s, "Mission Control · Agents", timeout=15)


def _agent_rows(screen):
    return [row for row in rows(screen) if "in-process" in row]


def _flat(content):
    """The text of a wire message content: a string, or its text/tool-result blocks."""
    if isinstance(content, str):
        return content
    parts = []
    for block in content or []:
        if isinstance(block, dict):
            parts.append(_flat(block.get("text", block.get("content", ""))))
    return "\n".join(parts)


def _tool_results(body):
    last = body["messages"][-1]
    assert last["role"] == "user", last
    return [block for block in last["content"] if isinstance(block, dict) and block.get("type") == "tool_result"]


def _find_on_stage(tui, text, steps=80):
    """Scroll the Stage up from its bottom (real Chat focus) until ``text`` is painted."""
    screen = tui.get_screen_text()
    if not tui._screen.cursor.hidden:
        tui.send(ESC)
        screen = tui.wait_until(lambda s: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=15)
    for _ in range(steps):
        if text in screen:
            return screen
        before = screen
        tui.send("k")
        screen = tui.wait_until(lambda s, before=before: s != before, "the Stage scrolling up", timeout=10)
    raise AssertionError(f"{text!r} never became visible on the Stage:\n{screen}")


TASK_PROMPT = "Delegate one echo to the subagent, then report what it said."


def _task_scene(path):
    """The model's side of the keeper: call `task`, (the child answers), then reply from the result."""
    turns = [
        _turn(TASK_PROMPT,
              _call("task", TASK_CALL_ID, description="Echo one word", prompt=CHILD_PROMPT,
                    subagent_type="echo-agent"), stop="tool_use"),
        _turn(CHILD_PROMPT, _text(CHILD_REPLY)),
        _turn(CHILD_REPLY, _text(PARENT_REPLY)),
    ]
    path.write_text(json.dumps({"scene": "task-tool-dispatches-subagent", "personas": {PERSONA: {"turns": turns}}}))


@contextlib.contextmanager
def _session(tmp_path, monkeypatch, write_scene):  # tmp_path: this leg's own scratch root
    """The real default binary at 80x24 against the loopback scene provider behind the holding forwarder,
    in an isolated HOME/workspace/config with the configured ``echo-agent``. Yields ``(tui, stub, proxy)``."""
    binary = harness._resolve_binary()[0]
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    for key in tuple(os.environ):
        if key.startswith(("ANTHROPIC_", "OPENAI_", "GEMINI_")) or key.endswith("_API_KEY"):
            monkeypatch.delenv(key)
    tmp_path.mkdir(parents=True, exist_ok=True)
    ws = tmp_path / "ws"
    ws.mkdir(parents=True, exist_ok=True)
    home, config = tmp_path / "home", ws / ".rustain"
    home.mkdir(parents=True)
    config.mkdir()
    _write_subagent_profile(config, "task-smoke")
    (config / "config.toml").write_text('[permissions]\nalways_tools = ["task", "Read", "Bash"]\n')
    write_custom_agent(ws, "echo-agent", "Echo one requested word for the delegation smoke.",
                       "You are a deterministic echo agent. Reply with the requested word only.\n",
                       allowed_tools=["Read"])
    # A deterministic $EDITOR: it rewrites the plan title and task 1's title in the TOML the product hands it.
    editor = tmp_path / "edit-plan.sh"
    editor.write_text(
        "#!/bin/sh\n"
        f"sed -i -e 's/^title = \"{PLAN_TITLE}\"$/title = \"{EDITED_TITLE}\"/' "
        f"-e 's/^title = \"{TASK_ONE}\"$/title = \"{EDITED_TASK_ONE}\"/' \"$1\"\n")
    editor.chmod(editor.stat().st_mode | stat.S_IEXEC)
    scene = tmp_path / "scene.json"
    write_scene(scene)
    with SceneStub(scene, tmp_path / "requests.jsonl") as stub, _HoldingProxy(stub.url, CHILD_PROMPT) as proxy:
        env = stub.env(PERSONA, home)
        env.update(ANTHROPIC_BASE_URL=proxy.url, RUSTAIN_MODELS_DEV_URL=proxy.url,
                   XDG_CONFIG_HOME=str(home / "config"), XDG_DATA_HOME=str(home / "data"),
                   RUSTAIN_PROFILE="task-smoke", RUST_LOG="warn", NO_PROXY="127.0.0.1,localhost",
                   EDITOR=str(editor), PATH=os.environ.get("PATH", "/usr/bin:/bin"))
        with harness.RustainTUI(binary=binary, build=False, workspace=ws,
                                allowed_tools=["task", "Read", "Bash"], env_overrides=env) as tui:
            assert tui._child.getwinsize() == (24, 80)
            tui.wait_until(lambda s: "Ready" in harness.status_row(s), "the launched TUI is Ready", timeout=30)
            yield tui, stub, proxy


def _assert_live_roster(tui):
    """While the child's provider request is held: one running roster row, and the mission strip agrees."""
    tui.wait_until(lambda s: re.search(r"(?:Agents|A) 1/1", harness.strip_row(s)),
                   "the mission strip counts one running agent", timeout=15)
    _open_agents_hub(tui)
    screen = tui.wait_until(
        lambda s: any(all(part in row for part in ("▶", "♦", "in-process", "running")) for row in _agent_rows(s)),
        "the running child row in the Agents roster", timeout=15)
    assert len(_agent_rows(screen)) == 1, screen
    tui.send(ESC)
    tui.wait_until(lambda s: HUB_TITLE not in s, "the Agents hub closed", timeout=15)


def _assert_finished_roster(tui):
    """After the result returned: the completed child is no longer a roster row (the registry drops it),
    so the tab paints its empty state with no `in-process` row left."""
    _open_agents_hub(tui)
    screen = tui.wait_until(
        lambda s: "No agents active." in s and not _agent_rows(s),
        "the empty Agents roster after the child completed", timeout=15)
    assert "Agents 1/1" not in harness.strip_row(screen), screen
    tui.send(ESC)
    tui.wait_until(lambda s: HUB_TITLE not in s, "the Agents hub closed", timeout=10)


def _assert_dispatch_wire(stub, proxy, turns, parent_turns, child_index, result_index, final_index=None):
    """The shared wire proof: descriptor, the child's own request, and its output back in the parent."""
    turn_rows = [row for row in stub.rows() if "turn" in row]
    assert [row["turn"] for row in turn_rows] == list(range(1, turns + 1)), turn_rows
    assert not any(row["desync"] for row in turn_rows), turn_rows
    assert all(row["path"] == "/v1/messages" and row["persona"] == PERSONA and row["stream"] is True
               for row in turn_rows), turn_rows
    parents = [row for index, row in enumerate(turn_rows) if index != child_index]
    assert len(parents) == parent_turns, parents
    assert all("task" in row["tool_names"] for row in parents), parents
    child_names = set(turn_rows[child_index]["tool_names"])
    assert "Read" in child_names and not child_names & {"task", "propose_plan"}, turn_rows[child_index]
    assert turn_rows[child_index]["last_user"] == CHILD_PROMPT, turn_rows[child_index]
    assert turn_rows[child_index]["tool_results"] == 0, turn_rows[child_index]
    others = [row for row in stub.rows() if "turn" not in row]
    assert all(row.get("kind") in {"health_check", "models_dev", "discovery", "probe", "title", "key_check"}
               for row in others), others
    assert not proxy.errors, proxy.errors
    assert len(proxy.bodies) == turns

    # The real `task` descriptor reached the model with its documented schema.
    descriptor = next(tool for tool in proxy.bodies[0]["tools"] if tool["name"] == "task")
    schema = descriptor.get("input_schema") or descriptor.get("parameters")
    assert schema["required"] == ["description", "prompt"], descriptor
    assert {"description", "prompt", "subagent_type"} <= set(schema["properties"]), descriptor
    assert descriptor["description"].startswith("Dispatch an isolated subagent task"), descriptor

    # The child is its own request carrying only the task's prompt, with the configured agent's tool.
    child_body = proxy.bodies[child_index]
    assert [(m["role"], _flat(m["content"])) for m in child_body["messages"]] == [("user", CHILD_PROMPT)], child_body
    assert "Read" in {tool["name"] for tool in child_body["tools"]}, child_body["tools"]
    assert "task" not in {tool["name"] for tool in child_body["tools"]}, child_body["tools"]

    # The child's real output returns as the parent's tool result for the exact call id, and the
    # parent's following request holds its exact reply.
    result = _tool_results(proxy.bodies[result_index])
    assert len(result) == 1 and result[0]["tool_use_id"] == TASK_CALL_ID, result
    assert not result[0].get("is_error"), result
    assert CHILD_REPLY in _flat(result[0].get("content")), result
    if final_index is not None:
        history = [(m["role"], _flat(m["content"])) for m in proxy.bodies[final_index]["messages"]]
        assert ("assistant", PARENT_REPLY) in history, history


def test_scene_task_tool_dispatches_subagent(tmp_path, monkeypatch):
    """The registered keeper: two native 80x24 legs, each with its own scratch root, loopback scene
    provider, request log and TUI process. Leg 1 proves the `task` tool -> real child -> live Agents
    roster -> result and exact parent reply. Leg 2 proves the PlanCard propose / reject / editor /
    approve legs and their real dispatch into the same `task` route. Neither leg is conditional."""
    _task_leg(tmp_path / "task", monkeypatch)
    _plan_card_leg(tmp_path / "plan", monkeypatch)


def _task_leg(tmp_path, monkeypatch):
    """The model calls the `task` tool for the configured `echo-agent`; the real child runs behind a held
    provider request, shows in the live Agents roster, and its real output returns in the parent's tool
    result and exact reply. Replaces the live-LLM donors `test_llm_delegates_to_subagent_via_task_tool`
    and `test_subagent_appears_in_panel_during_delegation` (one persona: the child shares the parent's
    provider router, so the three scene turns are parent call, child request, parent reply)."""
    with _session(tmp_path, monkeypatch, _task_scene) as (tui, stub, proxy):
        tui.send("\x1b[200~" + TASK_PROMPT + "\x1b[201~")
        tui.send(ENTER)
        tui.wait_until(lambda s: proxy.arrived.is_set(), "the child's provider request held at the forwarder",
                       timeout=25)
        assert not proxy.errors, proxy.errors
        held = [row for row in stub.rows() if "turn" in row]
        assert [(row["turn"], row["last_user"], row["tool_results"], row["desync"]) for row in held] == [
            (1, TASK_PROMPT, 0, False)], held
        assert len(proxy.bodies) == 2 and proxy.held_body is proxy.bodies[1]

        _assert_live_roster(tui)
        assert len([row for row in stub.rows() if "turn" in row]) == 1  # the child never reached the scene

        proxy.release.set()
        tui.wait_until(lambda s: PARENT_REPLY in s and "Ready" in harness.status_row(s),
                       "the parent's exact reply and Ready", timeout=25)
        _assert_finished_roster(tui)

    _assert_dispatch_wire(stub, proxy, turns=3, parent_turns=2, child_index=1, result_index=2)
    turn_rows = [row for row in stub.rows() if "turn" in row]
    assert [row["tool_results"] for row in turn_rows] == [0, 0, 1], turn_rows


def _plan_card_leg(tmp_path, monkeypatch):
    """Leg 2 of the keeper (approval through task 2's real Bash effect, not terminal plan status): the PlanCard donors folded into a native `task` session of its own: inline card and
    decision frame (propose / 80x24), real `n` (reject: notice and feedback turn), the deterministic editor
    changing the durable draft, real `y` (Executing and real dispatch), then the held child as above."""
    with _session(tmp_path, monkeypatch, _plan_scene) as (tui, stub, proxy):
        # Propose: the inline card (double border at 80 columns, numbered task, pending marker) while the
        # decision waits under Needs you ^X q, then the real decision frame with the current y/e/n rail.
        tui.send("\x1b[200~" + PROMPT + "\x1b[201~")
        tui.send(ENTER)
        _defer_to_chip(tui, DRAFT_TITLE)
        screen = tui.wait_until(lambda s: _stage_card(s, DRAFT_TITLE, [DRAFT_TASK], "[awaiting your decision"),
                                "the draft plan's inline Stage card", timeout=15)
        assert "[y]" not in screen and "Approve" not in screen, screen  # the Stage row paints no rail
        content = _reach_frame(tui, DRAFT_TITLE)
        assert DRAFT_TITLE in content and f"1. {DRAFT_TASK}" in content, content
        assert "Estimated: 1 tool calls, ~5s" in content, content

        # Reject: the product's notice and feedback turn (request 3); the model then revises.
        mark = tui.notification_mark()
        tui.send("n")

        # Edit: the editor changes the durable draft; the card returns pending with the edited title/task.
        content = _reach_frame(tui, PLAN_TITLE)
        assert PLAN_TITLE in content and f"1. {TASK_ONE}" in content and f"2. {TASK_TWO}" in content, content
        assert "Estimated: 3 tool calls, ~20s" in content, content
        tui.send("e")
        content = _reach_frame(tui, EDITED_TITLE)
        assert EDITED_TITLE in content and f"1. {EDITED_TASK_ONE}" in content, content
        assert f"2. {TASK_TWO}" in content and "Estimated: 3 tool calls, ~20s" in content, content
        assert PLAN_TITLE not in content and f"1. {TASK_ONE}" not in content, content

        # Approve: a real `y`; the plan executes and its first task turn calls `task`.
        tui.send("y")
        tui.wait_until(lambda s: proxy.arrived.is_set(), "the child's provider request held at the forwarder",
                       timeout=25)
        assert not proxy.errors, proxy.errors
        held = [row for row in stub.rows() if "turn" in row]
        assert [row["turn"] for row in held] == [1, 2, 3, 4, 5], held
        assert not any(row["desync"] for row in held), held
        assert held[4]["last_user"] == f"Now executing task 1: {EDITED_TASK_ONE}.", held[4]
        assert len(proxy.bodies) == 6 and proxy.held_body is proxy.bodies[5]
        tui.wait_until(lambda s: re.search(r"(?:Tasks|T) 0/2", harness.strip_row(s)) and "Decision:" not in s,
                       "an executing two-task plan and no pending decision", timeout=15)
        _assert_live_roster(tui)

        proxy.release.set()
        # Task 2's real Bash result and its own exact reply settle the session; no terminal plan
        # status is claimed here (the accepted 2/2 terminal proof is test_story_6_2a_task_execution).
        tui.wait_until(lambda s: TASK_TWO_REPLY in s and "Ready" in harness.status_row(s),
                       "task 2's exact reply and Ready", timeout=30)
        tui.wait_for_notification(REJECTION_NOTICE, mark, severity="Info", timeout=15)
        _assert_finished_roster(tui)
        _find_on_stage(tui, TASK_TWO_REPLY)
        _find_on_stage(tui, PARENT_REPLY)
        assert (tmp_path / "ws" / "task-two.txt").read_text() == TASK_TWO_MARKER

    _assert_dispatch_wire(stub, proxy, turns=9, parent_turns=8, child_index=5, result_index=6, final_index=7)
    turn_rows = [row for row in stub.rows() if "turn" in row]
    assert [row["tool_results"] for row in turn_rows] == [0, 1, 0, 1, 0, 0, 1, 0, 1], turn_rows
    last_users = [row["last_user"] for row in turn_rows]
    assert last_users[0] == PROMPT, last_users
    assert last_users[1].startswith(PLAN_PROPOSED) and last_users[3].startswith(PLAN_PROPOSED), last_users
    assert last_users[2].startswith(REJECTION_FEEDBACK), last_users
    assert last_users[4] == f"Now executing task 1: {EDITED_TASK_ONE}.", last_users
    assert last_users[7] == f"Now executing task 2: {TASK_TWO}.", last_users
    assert TASK_TWO_MARKER in last_users[8], last_users
    assert all("propose_plan" in row["tool_names"] for index, row in enumerate(turn_rows) if index != 5), turn_rows


def test_story_26_5_local_roster_says_local_and_the_jump_is_quiet_while_nobody_asks(tmp_path, monkeypatch):
    """Story 26.5 local slice, native 80x24: with no agent, `Ctrl+X j` says nothing needs the operator and
    opens nothing; with a real child running behind the held provider request the Agents row says
    `local` and `running`, the strip counts it without an ask, and the jump still opens nothing because a
    working child is not a request for attention."""
    with _session(tmp_path, monkeypatch, _task_scene) as (tui, stub, proxy):
        tui.send(CTRL_X)
        tui.wait_until(_leader_menu_open, "the Ctrl+X leader menu", timeout=15)
        tui.send("j")
        screen = tui.wait_until(lambda s: "Nothing needs you" in s, "the jump's Info toast with no agent", timeout=15)
        assert HUB_TITLE not in screen and "Agent \u00b7" not in screen, screen

        tui.send("\x1b[200~" + TASK_PROMPT + "\x1b[201~")
        tui.send(ENTER)
        tui.wait_until(lambda s: proxy.arrived.is_set(), "the child's provider request held at the forwarder",
                       timeout=25)
        tui.wait_until(lambda s: re.search(r"(?:Agents|A) 1/1", harness.strip_row(s)),
                       "the mission strip counts one running agent", timeout=15)
        assert "Ask" not in harness.strip_row(tui.get_screen_text())

        _open_agents_hub(tui)
        screen = tui.wait_until(
            lambda s: any(all(part in row for part in ("\u25b6", "\u2666", "in-process", " local ", "running"))
                          for row in _agent_rows(s)),
            "the running child row says local and running", timeout=15)
        assert len(_agent_rows(screen)) == 1, screen
        tui.send(ESC)
        tui.wait_until(lambda s: HUB_TITLE not in s, "the Agents hub closed", timeout=15)

        tui.send(CTRL_X)
        tui.wait_until(_leader_menu_open, "the Ctrl+X leader menu", timeout=15)
        tui.send("j")
        screen = tui.wait_until(lambda s: not _leader_menu_open(s), "the leader menu closed by the jump", timeout=15)
        assert HUB_TITLE not in screen and "Agent \u00b7" not in screen, screen

        proxy.release.set()
        tui.wait_until(lambda s: PARENT_REPLY in s and "Ready" in harness.status_row(s),
                       "the parent's exact reply and Ready", timeout=25)
