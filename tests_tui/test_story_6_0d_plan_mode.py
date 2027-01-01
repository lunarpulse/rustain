"""Story 6-0d: Plan Mode Workflow.

Tests for the complete Plan mode workflow:
- Entry via slash command (/plan on|off|toggle) and Shift+Tab cycle
- Periodic reminder injection (invisible to user, visible to LLM)
- Plan file lifecycle (slug generation, session-stable path)
- exit_plan_mode tool → PlanApprovalCard widget
- Mode handoff with synthetic message on approval

Non-API tests (structural / no LLM calls):
  - Mode switching via slash command and Shift+Tab
  - Status bar PLAN indicator
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import tempfile
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

import harness
import pytest
from fixtures.scene_provider import SceneStub
from harness import RustainTUI, mode_segment
from decision_frame_helpers import open_decision
from keys import CTRL_P, CTRL_T, ENTER, ESC, SHIFT_TAB
from test_story_10_x_subagent_llm_smoke import _HoldingProxy


# ── Structural / non-API tests ─────────────────────────────────────────────


def test_slash_command_plan_toggle_via_input(tui: RustainTUI):
    """Bug-fix E2E: ``/plan on|off|toggle`` typed in the input box moves the mode segment.

    Before the fix, /plan fell through to SubmitWithContext and was treated
    as a user-defined command, so the mode never changed. Every wait is a
    real transition of the status row's mode segment: not PLAN at spawn, then
    on → PLAN, off → Normal, toggle → PLAN, toggle → Normal.
    """
    assert mode_segment(tui.get_screen_text()) != "PLAN", "the TUI must not spawn in Plan mode"
    tui.send_message("/plan on")
    tui.wait_until(lambda s: mode_segment(s) == "PLAN", "the PLAN status segment after /plan on")
    tui.send_message("/plan off")
    tui.wait_until(lambda s: mode_segment(s) == "Normal", "Normal mode after /plan off")
    tui.send_message("/plan toggle")
    tui.wait_until(lambda s: mode_segment(s) == "PLAN", "Plan mode after /plan toggle from Normal")
    tui.send_message("/plan toggle")
    tui.wait_until(lambda s: mode_segment(s) == "Normal", "Normal mode after the second /plan toggle")


def test_shift_tab_in_input_cycles_modes(tui: RustainTUI):
    """AC5 + Story 21-2 AC9: Shift+Tab in input focus cycles Normal → AutoEdit → Plan → Normal;
    the command palette's ``mode:`` actions then move the same segment to Plan and back.

    Yolo is never reachable by cycling; only an explicit `/mode yolo` selects it.
    """
    tui.input_mode()
    segments = {"AutoEdit": "AUTOEDIT", "Plan": "PLAN", "Normal": "Normal"}
    for name, segment in segments.items():
        tui.send(SHIFT_TAB)
        tui.wait_until(lambda s, want=segment: mode_segment(s) == want, f"the {name} status segment")
    tui.set_permission_mode("plan")
    tui.wait_until(lambda s: mode_segment(s) == "PLAN", "the PLAN status segment after the palette action")
    tui.set_permission_mode("normal")
    tui.wait_until(lambda s: mode_segment(s) == "Normal", "Normal mode after the palette action")


# ── Deterministic native scenes: real binary, loopback SceneStub, 80x24 ─────

PLAN_DENIAL = "Plan mode is active; you cannot modify state. Revise the plan or call exit_plan_mode."


@contextmanager
def _scene_tui(tmp_path, monkeypatch, name, turns, needles=None, private_home=False,
               last_user_max=None, allowed_tools=(), hold=None):
    """One isolated 80x24 leg: loopback SceneStub, scratch HOME and workspace, no ambient env.

    ``allowed_tools`` pre-allows nothing by default, so any tool the mode policy does not itself
    allow or deny would have to open a permission prompt.

    ``hold`` keeps back the first request whose last user text carries it, until the test sets
    ``stub.held.release``.

    ``private_home`` puts HOME, the config dir and the XDG roots in a private directory under
    the runner's real home: outside /tmp (a sandbox writable root) and outside the workspace,
    so the real Landlock sandbox stays enforced and YOLO is permitted, confined.
    """
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    root = tmp_path / name
    workspace = root / "workspace"
    workspace.mkdir(parents=True)
    persona = f"scene-{name}"
    doc = {"scene": name, "personas": {persona: {"turns": [
        {"expect": expect, "stop_reason": stop, "content": content,
         "usage": {"input_tokens": 5, "output_tokens": 3}}
        for expect, stop, content in turns
    ]}}}
    if needles:
        doc["request_observations"] = {"needles": needles}
    scene = root / "scene.json"
    scene.write_text(json.dumps(doc), encoding="utf-8")
    with ExitStack() as stack:
        if private_home:
            home = Path(stack.enter_context(tempfile.TemporaryDirectory(
                prefix=".r60d-", dir=harness.PROTECTED_DATA_PARENT)))
        else:
            home = root / "home"
            home.mkdir()
        stub = stack.enter_context(SceneStub(scene, root / "requests.jsonl", last_user_max=last_user_max))
        env = {**stub.env(persona, home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}
        if private_home:
            env.update({
                "RUSTAIN_CONFIG_DIR": str(home / ".config" / "rustain"),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_DATA_HOME": str(home / ".local" / "share"),
                "XDG_CACHE_HOME": str(home / ".cache"),
            })
        if hold:
            stub.held = stack.enter_context(_HoldingProxy(stub.url, hold))
            env["ANTHROPIC_BASE_URL"] = stub.held.url
        with RustainTUI(
            build=False, workspace=workspace, allowed_tools=list(allowed_tools), env_overrides=env,
        ) as tui:
            assert tui._child.getwinsize() == (24, 80)
            yield tui, stub, persona, workspace


def _text(text):
    return [{"type": "text", "text": text}]


def _tool(name, **tool_input):
    return [{"type": "tool_use", "name": name, "input": tool_input}]


def _turn_rows(stub):
    return [row for row in stub.rows() if "turn" in row]


def _ready(screen):
    return "Ready" in harness.status_row(screen)


def _assert_no_permission_prompt(screen):
    assert "Decision: Permission" not in screen and "[y] Allow" not in screen, screen


def _wait_unprompted(tui, predicate, label, timeout=15):
    """Structural wait that fails the moment any permission prompt is painted."""
    def checked(screen):
        _assert_no_permission_prompt(screen)
        return predicate(screen)

    return tui.wait_until(checked, label, timeout=timeout)


def _enter_mode(tui, mode, segment):
    """Real palette ``mode:`` action, every key gated on the echoed palette query and the
    status row's own mode segment (bounded waits; a failure carries the last frame)."""
    tui.send(CTRL_P)
    tui.wait_until(lambda s: "Command Palette" in s, "the command palette", timeout=12)
    query = f"mode: {mode}"
    for end in range(1, len(query) + 1):
        tui.send(query[end - 1])
        tui.wait_until(
            lambda s, prefix="> " + query[:end]: any(prefix in row for row in s.split("\n")),
            f"palette query {query[:end]!r}", timeout=12,
        )
    tui.send(ENTER)
    tui.wait_until(
        lambda s: mode_segment(s) == segment and "Command Palette" not in s,
        f"the {segment} status segment with the palette closed", timeout=12,
    )


def _run_turn(tui, stub, message, turn_count, reply):
    """Submit ``message``; wait for its scripted final reply, Ready and ``turn_count`` wire turns."""
    tui.send_message(message)
    return _wait_unprompted(
        tui,
        lambda s: reply in s and _ready(s) and len(_turn_rows(stub)) == turn_count,
        f"{reply!r}, Ready and {turn_count} provider turns without a permission prompt",
    )


def _told_plan(text, workspace):
    """The plan file named by the plan-mode reminder in a request's ``text``."""
    found = re.search(r"plan file at (\S+\.md)\)", text)
    assert found, text
    plan = Path(found.group(1))
    assert plan.parent == workspace.resolve() / ".rustain" / "plans", plan
    return plan


def _sheet_text(screen, title):
    """Whitespace-normalised interior of a complete bordered sheet titled ``title``, else None."""
    rows = screen.splitlines()
    for start, row in enumerate(rows):
        left = row.find("┌ " + title)
        if left < 0:
            continue
        right = row.rfind("┐")
        if right <= left:
            continue
        for end in range(start + 1, len(rows)):
            line = rows[end]
            if len(line) <= right:
                break
            if line[left] == "└" and line[right] == "┘":
                interior = rows[start + 1:end]
                if not all(len(part) > right and part[left] == "│" and part[right] == "│"
                           for part in interior):
                    return None
                return " ".join(" ".join(part[left + 1:right] for part in interior).split())
    return None


def _stable_sheet(tui, title, ready, timeout=30):
    """A complete ``title`` sheet accepted by ``ready``, unchanged for longer than its inert window."""
    deadline = time.monotonic() + timeout
    previous, since = None, None
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        assert now < deadline, f"{title} did not stabilize:\n{screen}"
        text = _sheet_text(screen, title)
        if text is None or not ready(screen, text):
            previous, since = None, None
        elif screen != previous:
            previous, since = screen, now
        elif now - since >= 0.6:
            return screen, text


def _assert_wire(rows, persona):
    assert all(r["path"] == "/v1/messages" and r["persona"] == persona and r["stream"] is True
               and r["desync"] is False for r in rows), rows


def test_scene_modes_gate_real_tool_execution(tmp_path, monkeypatch):
    """Plan, AutoEdit and YOLO each gate a REAL tool call, observed on the wire, disk and screen.

    Replaces 5_0b ``test_plan_mode_blocks_standard_tools`` / ``test_autoedit_mode_auto_allows_write``
    / ``test_yolo_mode_status_bar_shows_warning``, 6_0c ``test_plan_mode_blocks_standard_tools_without_prompt``
    / ``test_yolo_mode_auto_approves_elevated`` and 6_0d ``test_plan_mode_read_succeeds_write_denied``.
    Nothing is pre-allowed (``allowed_tools=[]``), so the absence of a permission prompt is the
    mode policy's own decision; every wait fails at once if a permission sheet is painted.
    """
    read_name, read_bytes = "plan_read.txt", b"PLAN-READ-ALPHA\nPLAN-READ-BETA\n"
    denied_name = "plan_denied.txt"
    auto_name, auto_bytes = "autoedit_scratch.txt", b"AUTOEDIT-WRITE-OK\n"
    yolo_command = "printf 'yolo_%s\\n' marker"
    auto_result = f"Successfully wrote {len(auto_bytes)} bytes to {auto_name}"
    turns = [
        ("inspect the plan file", "tool_use", _tool("Read", file_path=read_name)),
        ("PLAN-READ-ALPHA", "end_turn", _text("plan read finished")),
        ("attempt the forbidden write", "tool_use",
         _tool("Write", file_path=denied_name, content="PLAN-WRITE-FORBIDDEN\n")),
        (PLAN_DENIAL, "end_turn", _text("plan write refused")),
        ("write under autoedit", "tool_use",
         _tool("Write", file_path=auto_name, content=auto_bytes.decode())),
        (auto_result, "end_turn", _text("autoedit write finished")),
        ("run under yolo", "tool_use", _tool("Bash", command=yolo_command)),
        ("yolo_marker", "end_turn", _text("yolo bash finished")),
    ]
    # YOLO stays guarded: the real Landlock sandbox is enforced, and HOME/config/XDG live in a
    # private directory outside /tmp and the workspace, so no writable root covers them.
    with _scene_tui(tmp_path, monkeypatch, "modes", turns,
                    private_home=True) as (tui, stub, persona, workspace):
        read_path, denied_path, auto_path = workspace / read_name, workspace / denied_name, workspace / auto_name
        read_path.write_bytes(read_bytes)
        tui.wait_until(lambda s: mode_segment(s) == "Normal", "the spawn-time Normal status segment", timeout=10)

        # ── Plan: the allowed Read returns the file's exact bytes; the Write is refused ──
        _enter_mode(tui, "plan", "PLAN")
        screen = _run_turn(tui, stub, "inspect the plan file", 2, "plan read finished")
        assert mode_segment(screen) == "PLAN"
        assert read_path.read_bytes() == read_bytes
        screen = _run_turn(tui, stub, "attempt the forbidden write", 4, "plan write refused")
        assert mode_segment(screen) == "PLAN"
        assert not denied_path.exists() and not list(workspace.rglob(denied_name))
        assert read_path.read_bytes() == read_bytes

        # ── AutoEdit: the same Write tool really writes, with no permission prompt ──
        _enter_mode(tui, "autoedit", "AUTOEDIT")
        assert not auto_path.exists()
        screen = _run_turn(tui, stub, "write under autoedit", 6, "autoedit write finished")
        assert mode_segment(screen) == "AUTOEDIT"
        assert auto_path.read_bytes() == auto_bytes
        assert not denied_path.exists()

        # ── YOLO: indicator on the status row, and an elevated Bash really runs unprompted ──
        _enter_mode(tui, "yolo", "YOLO")
        tui.send_message("run under yolo")
        warning = "⚠ YOLO confined to the workspace"
        screen = _wait_unprompted(
            tui,
            lambda s: "yolo bash finished" in s and warning in harness.status_row(s)
            and "✓ Bash" in s and len(_turn_rows(stub)) == 8,
            "the completed YOLO Bash turn with the exact YOLO warning and no prompt",
        )
        assert mode_segment(screen) == "YOLO" or warning in harness.status_row(screen), screen

        _enter_mode(tui, "normal", "Normal")
        tui.wait_until(_ready, "Ready after returning to Normal", timeout=15)

        rows = _turn_rows(stub)
        assert [r["turn"] for r in rows] == list(range(1, 9)), rows
        assert [r["tool_results"] for r in rows] == [0, 1, 0, 1, 0, 1, 0, 1], rows
        _assert_wire(rows, persona)
        # Read: the tool result the model received is the exact numbered file bytes.
        assert rows[1]["last_user"] == "1\tPLAN-READ-ALPHA\n2\tPLAN-READ-BETA", rows[1]
        # Write in Plan mode: the canonical denial is the tool result; no execution, no file.
        assert PLAN_DENIAL in rows[3]["last_user"], rows[3]
        assert "Successfully wrote" not in rows[3]["last_user"], rows[3]
        # AutoEdit Write: the executed tool's exact result.
        assert rows[5]["last_user"] == auto_result, rows[5]
        # YOLO Bash: real shell output, which the command text itself does not contain.
        assert "yolo_marker" in rows[7]["last_user"] and "yolo_marker" not in yolo_command, rows[7]


def test_scene_plan_is_shown_again_once_after_leaving_and_re_entering_plan_mode(tmp_path, monkeypatch):
    """Leaving Plan mode and entering it again through the real ``/plan`` handler shows the
    existing plan to the model on the first request after re-entry, and not on the second.

    The plan's path is read from the first request's plan-mode reminder (the stub keeps a longer
    ``last_user`` for this leg), the plan is written there, and the request log's needles say
    whether the re-entry envelope and a line of the plan arrived.
    """
    reentry, body = "<plan-mode-reentry>", "SCENE-PLAN-BODY-LINE"
    turns = [
        ("reentry one", "end_turn", _text("first reply")),
        ("reentry two", "end_turn", _text("second reply")),
        ("reentry three", "end_turn", _text("third reply")),
    ]
    with _scene_tui(tmp_path, monkeypatch, "planreentry", turns,
                    needles={"reentry": reentry, "body": body},
                    last_user_max=1000) as (tui, stub, persona, workspace):
        _enter_mode(tui, "plan", "PLAN")
        _run_turn(tui, stub, "reentry one", 1, "first reply")
        first = _turn_rows(stub)[0]["last_user"]
        found = re.search(r"plan file at (\S+\.md)\)", first)
        assert found, first
        plan = Path(found.group(1))
        assert plan.parent == workspace.resolve() / ".rustain" / "plans", plan
        plan.write_text(f"# Plan\n{body}\n", encoding="utf-8")

        tui.send_message("/plan off")
        tui.wait_until(lambda s: mode_segment(s) == "Normal", "Normal after /plan off")
        tui.send_message("/plan on")
        tui.wait_until(lambda s: mode_segment(s) == "PLAN", "PLAN after re-entering")
        _run_turn(tui, stub, "reentry two", 2, "second reply")
        _run_turn(tui, stub, "reentry three", 3, "third reply")

        rows = _turn_rows(stub)
        assert [r["request_observations"]["needle_present"] for r in rows] == [
            {"reentry": False, "body": False},
            {"reentry": True, "body": True},
            {"reentry": False, "body": False},
        ], rows


def test_scene_exit_plan_card_keeps_its_own_plan_while_another_tab_plans(tmp_path, monkeypatch):
    """The approval card names the plan file its turn was given and shows its text, and approving
    it executes that file, although another tab entered Plan mode with its own plan before the
    request (DF-EXIT-PLAN-EMPTY-CARD)."""
    line = "SCENE-CARD-PLAN-LINE"
    approved = "has been approved. Execute it."
    turns = [
        ("card one", "end_turn", _text("first reply")),
        ("other tab", "end_turn", _text("other tab reply")),
        ("card two", "tool_use", _tool("exit_plan_mode", summary="Card summary")),
        ("Plan sent for user approval.", "end_turn", _text("plan awaiting operator")),
        (approved, "end_turn", _text("plan approved turn finished")),
    ]

    with _scene_tui(tmp_path, monkeypatch, "plancard", turns,
                    last_user_max=1000) as (tui, stub, _persona, workspace):
        _enter_mode(tui, "plan", "PLAN")
        _run_turn(tui, stub, "card one", 1, "first reply")
        plan = _told_plan(_turn_rows(stub)[0]["last_user"], workspace)
        plan.write_text(f"# Plan\n{line}\n", encoding="utf-8")

        # A second tab makes a plan of its own.
        tui.send_message("/plan off")
        tui.wait_until(lambda s: mode_segment(s) == "Normal", "Normal after /plan off")
        tui.send(CTRL_T)
        tui.wait_until(lambda s: "Welcome to Rustain" in s, "a fresh second tab")
        tui.send(ESC)
        tui.send("2")
        tui.wait_until(lambda s: "Welcome to Rustain" in s, "the second tab in front")
        tui.send("i")
        tui.send_message("/plan on")
        tui.wait_until(lambda s: mode_segment(s) == "PLAN", "PLAN in the second tab")
        _run_turn(tui, stub, "other tab", 2, "other tab reply")
        other = _told_plan(_turn_rows(stub)[1]["last_user"], workspace)
        assert other != plan, other

        tui.send(ESC)
        tui.send("1")
        tui.wait_until(lambda s: "first reply" in s, "the first tab in front")
        tui.send("i")
        # This turn is between two reminders: its model knows only the plan it was told of before.
        tui.send_message("card two")
        tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 4 and _ready(s)
            and ("plan awaiting operator" in s or "Decision: Plan approval" in s),
            "the exit_plan_mode turn's reply with Ready", timeout=15,
        )
        open_decision(tui, "Plan approval", ("[y] Approve",), timeout=20)
        _screen, text = _stable_sheet(
            tui, "Decision: Plan approval", lambda _s, t: "Summary: Card summary" in t, timeout=15)
        assert f"Plan Approval — {plan.name}" in text, text
        assert line in text, text

        tui.send("y")
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 5 and "plan approved turn finished" in s,
                       "the approved plan's turn", timeout=15)
        assert _turn_rows(stub)[4]["last_user"] == f"The plan at {plan} {approved}", _turn_rows(stub)[4]


@pytest.mark.parametrize("planned_before", [False, True])
def test_scene_plan_mode_entered_mid_conversation_tells_the_model_its_plan_file(
        tmp_path, monkeypatch, planned_before):
    """The first request after Plan mode starts names the mode and the plan file although the
    conversation already has replies, the last one outside Plan mode, so the approval card shows
    that plan (DF-PLAN-MODE-ENTRY-UNTOLD)."""
    line = "SCENE-MID-PLAN-LINE"
    turns = [
        *([("mid zero", "end_turn", _text("earlier planning reply"))] if planned_before else []),
        ("mid one", "end_turn", _text("plain reply")),
        ("mid two", "end_turn", _text("planning reply")),
        ("mid three", "tool_use", _tool("exit_plan_mode", summary="Mid summary")),
        ("Plan sent for user approval.", "end_turn", _text("plan awaiting operator")),
    ]
    # The reminder is on the conversation's first user message, which only the whole request
    # shows: the holding proxy keeps the requests, and no request carries this text.
    with _scene_tui(tmp_path, monkeypatch, "planmid", turns,
                    hold="SCENE-HOLDS-NOTHING") as (tui, stub, _persona, workspace):
        if planned_before:
            _enter_mode(tui, "plan", "PLAN")
            _run_turn(tui, stub, "mid zero", 1, "earlier planning reply")
            _enter_mode(tui, "normal", "Normal")
        _run_turn(tui, stub, "mid one", 1 + planned_before, "plain reply")
        _enter_mode(tui, "plan", "PLAN")
        _run_turn(tui, stub, "mid two", 2 + planned_before, "planning reply")
        plain, planning = (json.dumps(body["messages"]) for body in stub.held.bodies[-2:])
        assert "plan file" not in plain, plain
        plan = _told_plan(planning, workspace)
        plan.write_text(f"# Plan\n{line}\n", encoding="utf-8")

        tui.send_message("mid three")
        open_decision(tui, "Plan approval", ("[y] Approve",), timeout=20)
        _screen, text = _stable_sheet(
            tui, "Decision: Plan approval", lambda _s, t: "Summary: Mid summary" in t, timeout=15)
        assert f"Plan Approval — {plan.name}" in text, text
        assert line in text, text


def test_scene_subagent_cannot_ask_for_the_sessions_plan_to_be_approved(tmp_path, monkeypatch):
    """A subagent still running when Plan mode starts was given no plan file: its request for
    approval raises no card, which an operator could only answer for the session's own plan, and
    its model is told why (DF-EXIT-PLAN-WITHOUT-ASSIGNMENT)."""
    child = "SCENE-CHILD-PROMPT"
    turns = [
        ("own plan", "end_turn", _text("own plan reply")),
        ("delegate", "tool_use", _tool("task", description="Look around", prompt=child)),
        (child, "tool_use", _tool("exit_plan_mode", summary="Child summary")),
        ("Nothing was sent for approval", "end_turn", _text("child answer")),
        ("child answer", "end_turn", _text("parent reply")),
    ]
    with _scene_tui(tmp_path, monkeypatch, "planchild", turns, last_user_max=1000,
                    allowed_tools=["task"], hold=child) as (tui, stub, persona, workspace):
        _enter_mode(tui, "plan", "PLAN")
        _run_turn(tui, stub, "own plan", 1, "own plan reply")
        _told_plan(_turn_rows(stub)[0]["last_user"], workspace).write_text("# The session's plan\n", encoding="utf-8")
        _enter_mode(tui, "normal", "Normal")

        tui.send_message("delegate")
        assert stub.held.arrived.wait(30), tui.get_screen_text()
        _enter_mode(tui, "plan", "PLAN")
        stub.held.release.set()
        screen = tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 5 and "parent reply" in s and _ready(s),
            "the parent's reply after the subagent's answer", timeout=30)
        assert "Needs you" not in screen and "Plan approval" not in screen, screen
        _assert_wire(_turn_rows(stub), persona)
        assert not stub.held.errors, stub.held.errors


def test_scene_exit_plan_approval_starts_normal_turn(tmp_path, monkeypatch):
    """Real ``exit_plan_mode`` raises the approval card; real ``y`` leaves Plan mode and sends the
    exact synthetic follow-up as the next provider request. Plan mode entered again after that
    turn is told to the model again.

    Replaces 6_0d ``test_exit_plan_mode_triggers_approval_card`` and
    ``test_approve_plan_switches_to_normal_and_auto_fires``.
    """
    summary = "Scene plan summary"
    approved = "has been approved. Execute it."
    turns = [
        ("write the plan then exit", "tool_use", _tool("exit_plan_mode", summary=summary)),
        ("Plan sent for user approval.", "end_turn", _text("plan awaiting operator")),
        (approved, "end_turn", _text("plan approved turn finished")),
        ("plan again", "end_turn", _text("planning again reply")),
    ]
    with _scene_tui(tmp_path, monkeypatch, "planexit", turns,
                    needles={"approved": approved}, hold="SCENE-HOLDS-NOTHING") as (tui, stub, persona, workspace):
        _enter_mode(tui, "plan", "PLAN")
        tui.send_message("write the plan then exit")
        # The turn ends with the approval parked behind the Needs-you chip (typed during the
        # auto-open window, so it is not yet a frame): the Stage shows the turn's own reply.
        tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 2 and _ready(s) and mode_segment(s) == "PLAN"
            and ("plan awaiting operator" in s or "Decision: Plan approval" in s),
            "the exit_plan_mode turn's reply with Ready and PLAN", timeout=15,
        )
        # Real Ctrl+X q list -> exact Plan approval row -> Enter -> inert window, then the frame.
        open_decision(tui, "Plan approval", ("[y] Approve",), timeout=20)

        def card_ready(screen, text):
            return (len(_turn_rows(stub)) == 2 and mode_segment(screen) == "PLAN"
                    and "Plan Approval — " in text and f"Summary: {summary}" in text)

        screen, text = _stable_sheet(tui, "Decision: Plan approval", card_ready, timeout=15)
        slug = re.search(r"Plan Approval — (\S+)\.md", text)
        assert slug, text
        for action in ("[y] Approve", "[a] Approve + auto-edit", "[n] Reject", "[e] Edit", "[Esc] Later"):
            assert action in text, (action, text)
        assert len(_turn_rows(stub)) == 2

        tui.send("y")
        tui.wait_until(
            lambda s: "Decision: Plan approval" not in s and mode_segment(s) == "Normal"
            and "plan approved turn finished" in s and _ready(s) and len(_turn_rows(stub)) == 3,
            "the approved plan's Normal-mode turn: card gone, Normal, reply, Ready, three provider turns",
            timeout=15,
        )
        stage = tui.get_screen_text()
        stage_synthetic = stage.partition("⤷ You:")[2].partition("\nYou:")[0]
        assert "The plan at" in stage_synthetic, stage
        assert " ".join(approved.split()) in " ".join(stage_synthetic.split()), stage

        def stored_synthetic():
            try:
                sessions = tui.sessions_dir()
                if sessions is None or not sessions.is_dir():
                    return None
                (found,) = list(sessions.rglob("conversation.json"))
                messages = json.loads(found.read_text(encoding="utf-8"))["messages"]
            except (OSError, ValueError, KeyError):
                return None
            approvals = {m["content"] for m in messages
                         if m.get("role") == "user" and m["content"].endswith(approved)}
            return next(iter(approvals)) if len(approvals) == 1 else None

        tui.wait_until(lambda s: stored_synthetic() is not None,
                       "the product's persisted synthetic user message", timeout=15)
        stored = stored_synthetic()
        plans = re.escape(str(workspace.resolve() / ".rustain" / "plans"))
        assert re.fullmatch(rf"The plan at {plans}/[^/\n]+\.md {re.escape(approved)}", stored), stored
        rows = _turn_rows(stub)
        assert [(r["turn"], r["tool_results"]) for r in rows] == [(1, 0), (2, 1), (3, 0)], rows
        _assert_wire(rows, persona)
        assert "exit_plan_mode" in rows[0]["tool_names"], rows[0]
        assert rows[1]["last_user"] == "Plan sent for user approval.", rows[1]
        assert rows[2]["last_user"] == stored[:120], rows[2]
        assert rows[2]["request_observations"]["composed_user_sha256"] == hashlib.sha256(
            stored.encode("utf-8")).hexdigest(), rows[2]
        assert [r["request_observations"]["needle_present"] for r in rows] == [
            {"approved": False}, {"approved": False}, {"approved": True},
        ], rows

        # The approved turn ran without a plan file although the mode changed only after it started.
        plan_file = Path(stored.removeprefix("The plan at ").removesuffix(" " + approved))
        _enter_mode(tui, "plan", "PLAN")
        _run_turn(tui, stub, "plan again", 4, "planning again reply")
        assert _told_plan(json.dumps(stub.held.bodies[-1]["messages"]), workspace) == plan_file
