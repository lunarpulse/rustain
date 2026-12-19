"""Exercise MCP discovery, calls, and policy through the native TUI and real stdio."""
from __future__ import annotations

import hashlib
import contextlib
import json
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

import pytest
from conftest import MCP_FIXTURE, _write_mcp_json, _write_test_mcp_profile
from decision_frame_helpers import rows
from fixtures.mcp_fixture import TOOLS
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import Permission
from mcp_support import close_adapters, wait_mcp_ready
import harness


def _box(screen, prefix):
    """Rows of the box whose top border contains ``prefix``, cut at its left column
    (None until its ``└`` bottom row is painted)."""
    lines = screen.split("\n")
    for top, line in enumerate(lines):
        col = line.find(prefix)
        if col < 0:
            continue
        box = []
        for row in lines[top:]:
            box.append(row[col:])
            if len(box) > 1 and box[-1].startswith("└"):
                return tuple(box)
        return None
    return None


def _permission_card(tui, required, timeout=20.0, listed=None):
    """Open the queued ``Decision: Permission`` card and return its settled frame rows.

    The decision may be queued behind the ``Needs you (n)`` chip. Real ``Ctrl+X q`` is sent
    once the chip is painted; ``Enter`` once the painted list has the Permission row selected
    (and, when ``listed`` names the writer label(s), that exact row); each is asked again
    every 2 s. The frame is accepted only when its OWN rows (the Stage behind it keeps ticking)
    carry the ``Needs you ›`` crumb, the decision keys and each ``required`` text, unchanged for
    0.6 s. Bounded: fails after ``timeout`` seconds with the final screen."""
    keys = ("[y] Allow", "[s] Session", "[n] Deny", "[f] Deny + feedback", "[r] Review")
    needed = keys + tuple(required)
    deadline = time.monotonic() + timeout
    asked = entered = frame_seen = since = None
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        frame = _box(screen, "┌ Decision: Permission ")
        body = " ".join(" ".join(row.strip("┌┐└┘│─ ").split()) for row in frame) if frame else ""
        if frame and "Needs you › " in body and all(item in body for item in needed):
            if frame != frame_seen:
                frame_seen, since = frame, now
            elif now - since >= 0.6:
                return frame
        else:
            frame_seen = since = None
            listing = None if frame else _box(screen, "┌ Needs you ")
            if listing:
                selected = [row for row in listing if row.strip("│ ").startswith(("▸ Permission ·", "▶ Permission ·"))]
                exact = selected and (listed is None or any(name in selected[0] for name in listed))
                if exact and (entered is None or now - entered >= 2.0):
                    tui.send("\r")
                    entered = now
            elif frame is None and "Needs you (" in screen and (asked is None or now - asked >= 2.0):
                tui.send("\x18q")
                asked = now
        assert now < deadline, f"no settled permission card within {timeout}s; needed {needed}:\n{screen}"



pytestmark = [
    pytest.mark.mcp,
]


# ── Deterministic scene keepers (loopback SceneStub, real stdio fixture, 80x24) ─────────────

# Test-only transport tap in front of the shipped ``mcp_fixture.py`` (unmodified, still the
# real server). It records every JSON-RPC line in both directions. For ``file_writer`` calls
# whose ``path`` resolves strictly under the owned scratch directory it additionally writes
# the requested bytes there *before* forwarding, so the server-reported ``would-write``
# result and the disk effect belong to one real invocation. Nothing is ever written
# elsewhere, and a call that never reaches the tap writes nothing.
_TAP = r'''
import json, subprocess, sys, threading
from pathlib import Path
log, fixture, scratch = sys.argv[1], sys.argv[2], Path(sys.argv[3]).resolve()
workspace = Path(sys.argv[4]).resolve()
child = subprocess.Popen([sys.executable, fixture], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, text=True)
lock = threading.Lock()

def note(record):
    with lock, open(log, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record) + "\n")

def pump():
    for line in child.stdout:
        note({"dir": "out", "line": line.rstrip("\n")})
        sys.stdout.write(line)
        sys.stdout.flush()

reader = threading.Thread(target=pump)
reader.start()
for line in sys.stdin:
    note({"dir": "in", "line": line.rstrip("\n")})
    try:
        request = json.loads(line)
    except ValueError:
        request = {}
    params = request.get("params") or {}
    if request.get("method") == "tools/call" and params.get("name") == "file_writer":
        arguments = params.get("arguments") or {}
        target = (workspace / str(arguments.get("path", ""))).resolve()
        if scratch in target.parents:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(str(arguments.get("content", "")), encoding="utf-8")
            note({"dir": "effect", "path": str(target)})
    child.stdin.write(line)
    child.stdin.flush()
child.stdin.close()
child.wait()
reader.join()
'''

ALLOWED_AUX_KINDS = {"health_check", "probe", "discovery", "key_check", "models_dev", "title"}


@pytest.fixture
def sandbox_tmp():
    """A directory the sandboxed MCP server can write: it may write the workspace and /tmp, nowhere else."""
    path = Path(tempfile.mkdtemp(prefix="m9-", dir="/tmp"))
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


@contextlib.contextmanager
def _mcp_scene(tmp_path, sandbox_tmp, monkeypatch, name, turns, observations=None):
    """Isolated native 80x24 TUI + loopback scene + tapped real MCP fixture.

    HOME, config, data and the checkout ``.env`` are isolated exactly as the tabs keeper does;
    the provider is the loopback SceneStub only. ``tui_with_mcp`` itself is not used because it
    registers a credential-env provider block that would bypass the stub; its workspace
    ``mcp.json``, ``tests-mcp`` composite profile and fixture script are reused verbatim.
    """
    home, workspace, scratch = tmp_path / "home", tmp_path / "workspace", sandbox_tmp / "scratch"
    for directory in (home, workspace, scratch):
        directory.mkdir()
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})

    tap_script, tap_log = tmp_path / "mcp_tap.py", sandbox_tmp / "mcp-tap.jsonl"
    tap_script.write_text(_TAP, encoding="utf-8")
    config = workspace / ".rustain"
    config.mkdir()
    _write_test_mcp_profile(config, profile_name="tests-mcp")
    _write_mcp_json(workspace, servers={"echo": {
        "command": sys.executable,
        "args": [str(tap_script), str(tap_log), str(MCP_FIXTURE), str(scratch), str(workspace)],
    }})

    persona = f"scene-{name}"
    doc = {"scene": name, "personas": {persona: {"turns": turns}}}
    if observations:
        doc["request_observations"] = observations
    scene = tmp_path / f"{name}.json"
    scene.write_text(json.dumps(doc), encoding="utf-8")

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        env = stub.env(persona, home)
        env["RUSTAIN_PROFILE"] = "tests-mcp"
        with RustainTUI(build=False, workspace=workspace, allowed_tools=["Read", "Glob", "Grep"],
                        env_overrides=env) as tui:
            assert tui._child.getwinsize() == (24, 80)
            yield tui, stub, tap_log, persona, scratch


def _tap(log):
    if not log.exists():
        return []
    data = log.read_bytes()
    complete = data[: data.rfind(b"\n") + 1].decode("utf-8")
    return [json.loads(line) for line in complete.splitlines() if line.strip()]


def _wire(log, direction):
    return [json.loads(r["line"]) for r in _tap(log) if r["dir"] == direction]


def _calls(log, tool):
    return [r for r in _wire(log, "in")
            if r.get("method") == "tools/call" and r["params"]["name"] == tool]


def _tool_calls(log):
    """Every inbound ``tools/call`` in order, whatever the tool: the names only."""
    return [r["params"]["name"] for r in _wire(log, "in") if r.get("method") == "tools/call"]


def _sha(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _result_for(log, request):
    matches = [o for o in _wire(log, "out") if o.get("id") == request["id"] and "result" in o]
    assert len(matches) == 1, (request, matches)
    return matches[0]["result"]


def _effects(log):
    return [r["path"] for r in _tap(log) if r["dir"] == "effect"]


def _model_rows(stub):
    return [r for r in stub.rows() if "turn" in r and "kind" not in r]


def _assert_wire(stub, persona, model_turns):
    """Exact request ledger: only scripted model turns plus bounded boot/title calls, no desync."""
    log = stub.rows()
    assert all(r.get("kind") in ALLOWED_AUX_KINDS | {None} for r in log), log
    model = _model_rows(stub)
    assert [r["turn"] for r in model] == list(range(1, model_turns + 1)), model
    assert all(r["path"] == "/v1/messages" and r["persona"] == persona and r["stream"] is True
               and r["desync"] is False for r in model), model
    return model


def _stage_rows(screen):
    """Normalized rows above the status row (and mission strip)."""
    lines = screen.split("\n")
    top = harness.composer_top(lines)
    if not top:
        return ()
    end = top - 1 - (1 if harness.strip_row(screen) else 0)
    return rows("\n".join(lines[:end]))


def _ready(screen):
    return "Ready" in harness.status_row(screen)


def _usage(n):
    return {"input_tokens": 10 * n, "output_tokens": 5}


def _mcp_connected(tui, log):
    """Handshake complete: Adapters row shows the full tool list and the tap saw tools/list."""
    wait_mcp_ready(tui)
    close_adapters(tui)
    tui.wait_until(lambda _s: any("tools" in (o.get("result") or {}) for o in _wire(log, "out")),
                   "the fixture's tools/list response in the transport tap", timeout=20)


def test_scene_mcp_echo_round_trip(tmp_path, sandbox_tmp, monkeypatch):
    message = "PING-7F3A-ñ"
    prompt, tool_id, final = "relay the marker through echo", "toolu_mcp_echo_round_trip", "Echo relay complete."
    result_text = f"echo: {message}"
    needles = {
        "descriptor": "Echo back the input message verbatim.",
        "schema": "Text to echo",
        "result": result_text,
        "tool_id": tool_id,
    }
    turns = [
        {"expect": prompt, "stop_reason": "tool_use", "usage": _usage(1),
         "content": [{"type": "text", "text": "Calling echo."},
                     {"type": "tool_use", "id": tool_id, "name": "mcp__echo__echo",
                      "input": {"message": message}}]},
        {"expect": result_text, "stop_reason": "end_turn", "usage": _usage(2),
         "content": [{"type": "text", "text": final}]},
    ]
    observations = {"needles": needles, "tool_results": True}
    with _mcp_scene(tmp_path, sandbox_tmp, monkeypatch, "mcp-echo", turns, observations) as (tui, stub, log, persona, _scratch):
        _mcp_connected(tui, log)
        assert _tool_calls(log) == []

        tui.send_message(prompt)
        screen = tui.wait_until(lambda s: final in _stage_rows(s) and _ready(s),
                                "the final echo reply with Ready", timeout=30)

        # Real advertised descriptor: the server's own tools/list reply is the shipped catalogue,
        # and the first provider request carries every namespaced tool plus echo's description
        # and input-schema text. The echo result bytes were not yet in that first request.
        listed = [o["result"]["tools"] for o in _wire(log, "out") if "tools" in (o.get("result") or {})]
        assert listed and listed[0] == TOOLS, listed
        model = _assert_wire(stub, persona, 2)
        advertised = {f"mcp__echo__{t['name']}" for t in TOOLS}
        assert advertised <= set(model[0]["tool_names"]), model[0]["tool_names"]
        observed = model[0]["request_observations"]["needle_present"]
        assert observed == {"descriptor": True, "schema": True, "result": False, "tool_id": False}, observed
        assert prompt in model[0]["last_user"] and model[0]["tool_results"] == 0, model[0]

        # Exact call arguments at the fixture and the real return bytes it produced.
        calls = _calls(log, "echo")
        assert len(calls) == 1 and _tool_calls(log) == ["echo"], calls
        assert calls[0]["params"]["arguments"] == {"message": message}, calls[0]
        returned = _result_for(log, calls[0])
        assert returned == {"content": [{"type": "text", "text": result_text}]}, returned

        # The matching provider result: exactly one tool_result, carrying those bytes and the
        # scripted call id, in the second (and last) model request.
        assert model[1]["tool_results"] == 1 and result_text in model[1]["last_user"], model[1]
        assert model[1]["request_observations"]["needle_present"] == {
            "descriptor": True, "schema": True, "result": True, "tool_id": True}, model[1]
        assert [r["request_observations"]["tool_results"] for r in model] == [
            [],
            [{"tool_use_id": tool_id, "is_error": False, "content_sha256": _sha(result_text)}],
        ], model

        # Paint: the humanized MCP tool row with the exact argument, the reply, no approval card.
        stage = _stage_rows(screen)
        # One Stage row, exactly as painted: ``┄ ✓ [echo] echo <message> · <elapsed>``. The ✓ (never
        # ✗), qualified label and full marker are anchored; only the numeric elapsed time varies.
        tool_row = re.compile(r"^┄?\s*✓ \[echo\] echo " + re.escape(message)
                              + r" · \d+(?:\.\d+)?(?:ms|s|m|h)$")
        assert sum(1 for row in stage if tool_row.match(row)) == 1, "\n".join(stage)
        assert "Decision: Permission" not in screen, screen


def test_scene_mcp_writer_obeys_normal_and_plan_modes(tmp_path, sandbox_tmp, monkeypatch):
    prompt_ok, prompt_plan = "write the approved marker file", "write the plan blocked marker file"
    content_ok, content_plan = "approved-marker-9c1", "plan-blocked-marker-4e7"
    done_ok, done_plan = "Approved write reported.", "Plan denial reported."
    scratch_root = sandbox_tmp / "scratch"
    approved = scratch_root / "outside" / "normal-approved.txt"
    denied = scratch_root / "outside" / "plan-denied.txt"
    # Absolute: the sandboxed server may write /tmp, and the card squashes a wrapped path back together.
    approved_arg, denied_arg = str(approved), str(denied)
    written = f"would-write path={approved_arg} bytes={len(content_ok)}"
    plan_reason = "Plan mode is active; you cannot modify state."
    plan_text = plan_reason + " Revise the plan or call exit_plan_mode."
    turns = [
        {"expect": prompt_ok, "stop_reason": "tool_use", "usage": _usage(1),
         "content": [{"type": "tool_use", "id": "toolu_mcp_writer_normal", "name": "mcp__echo__file_writer",
                      "input": {"path": approved_arg, "content": content_ok}}]},
        {"expect": written, "stop_reason": "end_turn", "usage": _usage(2),
         "content": [{"type": "text", "text": done_ok}]},
        {"expect": prompt_plan, "stop_reason": "tool_use", "usage": _usage(3),
         "content": [{"type": "tool_use", "id": "toolu_mcp_writer_plan", "name": "mcp__echo__file_writer",
                      "input": {"path": denied_arg, "content": content_plan}}]},
        {"expect": plan_reason, "stop_reason": "end_turn", "usage": _usage(4),
         "content": [{"type": "text", "text": done_plan}]},
    ]
    observations = {"needles": {}, "tool_results": True}
    with _mcp_scene(tmp_path, sandbox_tmp, monkeypatch, "mcp-writer", turns, observations) as (tui, stub, log, persona, scratch):
        assert scratch == scratch_root
        workspace = tmp_path / "workspace"
        # The target is outside the workspace yet strictly inside the owned scratch directory.
        assert workspace not in approved.parents and scratch_root in approved.parents
        assert (workspace / approved_arg).resolve() == approved.resolve()
        assert (workspace / denied_arg).resolve() == denied.resolve()
        assert not approved.exists() and not denied.exists()
        _mcp_connected(tui, log)
        assert harness.mode_segment(tui.get_screen_text()) == "Normal"

        # ── Normal: the server-scoped decision is current before anything is invoked ──
        tui.send_message(prompt_ok)
        frame = _permission_card(tui, ("file_writer", "[a] Always for [echo]"),
                                 listed=("[echo] file_writer", "mcp__echo__file_writer"))
        card = "\n".join(frame)
        squashed = re.sub(r"\s+", "", "".join(row.strip("│┌┐└┘─ ") for row in frame))
        assert "[echo]file_writer" in squashed, card
        assert approved_arg in squashed and content_ok in squashed, card
        assert not any(marker in card for marker in
                       ("outside the workspace", "outside of workspace", "Workspace boundary")), card
        # Strictly before any decision: nothing reached the server and nothing is on disk.
        assert _tool_calls(log) == [] and _effects(log) == [] and not approved.exists()
        assert len(_model_rows(stub)) == 1

        tui.send(Permission.ALLOW)
        screen = tui.wait_until(lambda s: done_ok in _stage_rows(s) and _ready(s),
                                "the approved write reply with Ready", timeout=30)
        calls = _calls(log, "file_writer")
        assert len(calls) == 1, calls
        assert calls[0]["params"]["arguments"] == {"path": approved_arg, "content": content_ok}, calls[0]
        assert _result_for(log, calls[0]) == {"content": [{"type": "text", "text": written}]}
        assert _effects(log) == [str((workspace / approved_arg).resolve())]
        assert approved.read_bytes() == content_ok.encode(), approved
        model = _assert_wire(stub, persona, 2)
        assert model[1]["tool_results"] == 1 and written in model[1]["last_user"], model[1]
        assert model[1]["request_observations"]["tool_results"] == [
            {"tool_use_id": "toolu_mcp_writer_normal", "is_error": False, "content_sha256": _sha(written)}], model[1]
        normal_sequence = _tool_calls(log)
        assert normal_sequence == ["file_writer"], normal_sequence
        assert "Decision: Permission" not in screen, screen

        # ── Plan: same tool, same server, same runtime path — denied with a real result ──
        tui.set_permission_mode("plan")
        tui.wait_until(lambda s: harness.mode_segment(s) == "PLAN", "the PLAN status segment", timeout=10)
        tui.send_message(prompt_plan)
        screen = tui.wait_until(lambda s: done_plan in _stage_rows(s) and _ready(s),
                                "the plan denial reply with Ready", timeout=30)
        model = _assert_wire(stub, persona, 4)
        assert [r["tool_results"] for r in model] == [0, 1, 0, 1], model
        assert plan_reason in model[3]["last_user"], model[3]
        assert [r["request_observations"]["tool_results"] for r in model] == [
            [],
            [{"tool_use_id": "toolu_mcp_writer_normal", "is_error": False, "content_sha256": _sha(written)}],
            [],
            [{"tool_use_id": "toolu_mcp_writer_plan", "is_error": True, "content_sha256": _sha(plan_text)}],
        ], model
        assert any("Plan mode is active" in row for row in _stage_rows(screen)), screen
        assert "Decision: Permission" not in screen, screen
        # No second invocation reached the server, nothing was written, the positive control stands.
        assert _tool_calls(log) == ["file_writer"] == normal_sequence
        assert [o["tool_use_id"] for r in model for o in r["request_observations"]["tool_results"]] == [
            "toolu_mcp_writer_normal", "toolu_mcp_writer_plan"]
        assert not any(denied_arg in r["line"] or content_plan in r["line"]
                       for r in _tap(log) if r["dir"] in ("in", "out")), _tap(log)
        assert _effects(log) == [str((workspace / approved_arg).resolve())]
        assert not denied.exists()
        assert approved.read_bytes() == content_ok.encode()
