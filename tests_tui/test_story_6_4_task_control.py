"""Story 6-4: Task Control: native Mission Control key, cancel-confirm and refusal proofs.

The real default binary at 80x24 against a loopback SceneStub; fixture and helpers live in
``test_story_6_3_task_panel.py``.
"""

from __future__ import annotations

import harness
from keys import ENTER, CTRL_P, ESC
from test_story_6_3_task_panel import (
    DONE, PENDING, RUNNING, _alive, _assert_wire, _bash_call, _frame, _open_tasks,
    _open_window, _plan_leg, _plan_summary, _plain, _propose_and_approve, _rail, _settle, _tab_shows,
    _text, _turn_rows, _wire_plan,
)

# ═════════════════════════════════════════════════════════════════════════════
# Native scene proofs (fixture and helpers: test_story_6_3_task_panel.py)
# ═════════════════════════════════════════════════════════════════════════════

AAA_BODY = "AAA-BODY first output text"
BBB_BODY = "BBB-BODY second output text"
NOT_OFFERED = ("cannot be paused", "cannot be skipped", "No active plan")


def _inert(tui, keys):
    """Each key leaves the Mission Control frame on top byte-for-byte unchanged."""
    for key in keys:
        before = _frame(_settle(tui))[0]
        tui.send(key)
        after = _frame(_settle(tui))
        assert after is not None and after[0] == before, f"{key!r} changed the frame:\n" + "\n".join(before)


def _open_cancel_card(tui):
    """The cancel-plan decision as the product nests it over the hub: first the list
    (`... › Decision: Cancel plan › Needs you`, selected `▸ Cancel plan · T64`), Enter on that
    row, then the card frame with its y/n rail, unchanged across the inert interval."""
    rails = ("[y] Cancel all", "[n] Keep running")

    def tops(screen):
        return [row for row in screen.split("\n") if "┌" in row and "Decision: Cancel plan" in row]

    def card(screen):
        return (any("Needs you" not in row for row in tops(screen))
                and all(part in screen for part in rails))

    def listing(screen):
        return (any("› Needs you" in row for row in tops(screen))
                and any("▸ Cancel plan · T64" in row for row in screen.split("\n")))

    screen = tui.wait_until(lambda s: card(s) or listing(s), "the Cancel plan list or card", timeout=12)
    if not card(screen):
        _settle(tui, quiet=0.8)
        tui.send(ENTER)
        tui.wait_until(card, "the Cancel plan card with its y/n rail", timeout=12)
    return _settle(tui, quiet=0.8)


def _two_done(gate):
    return [("Now executing task 1", "end_turn", _text(AAA_BODY)),
            ("Now executing task 2", "end_turn", _text(BBB_BODY))]


def test_scene_completed_plan_panel_and_window_keys_act_only_where_the_rail_offers_them(tmp_path, monkeypatch):
    """Replaces ``test_all_panel_keys_after_plan`` against current product behavior.

    On a finished plan the Tasks tab rail offers Open but not Pause, Skip or Cancel plan, so
    `p`, `s`, `x`, `n` leave the frame unchanged and raise no notice (the old "cannot be
    paused/skipped" notices are no longer reachable by these keys). `Enter` opens the window,
    whose rail offers Copy and Back but no Retry, Skip, Edit or Pause: `p`, `s`, `r`, `e` leave
    it unchanged; `c` writes exactly the task's result to the scratch clipboard sink with a
    Success notice; two `Esc` close the window then the tab. The notification log holds none of
    the refusal wordings, and no request follows the plan's own.
    """
    titles = ["Print aaa", "Print bbb"]
    with _plan_leg(tmp_path, monkeypatch, "keys", "T64", titles, _two_done) as leg:
        tui = leg.tui
        _propose_and_approve(leg)
        _plan_summary(leg, 2, 2)
        rows = {1: (DONE, titles[0]), 2: (DONE, titles[1])}
        _open_tasks(tui)
        screen = tui.wait_until(lambda s: _tab_shows(s, rows, 1), "two Completed rows, row 1 marked", timeout=15)
        rail = _rail(_frame(screen)[0])
        assert "Open" in rail, rail
        for absent in ("Pause", "Skip", "Cancel plan"):
            assert absent not in rail, rail
        _inert(tui, "psxn")

        window = _open_window(tui, 1, titles[0])
        rail = _rail(window)
        assert "Copy" in rail and "Back" in rail and AAA_BODY in _plain(window), rail
        for absent in ("Retry", "Skip", "Edit", "Pause"):
            assert absent not in rail, rail
        _inert(tui, "psre")
        mark = tui.notification_mark()
        tui.send("c")
        tui.wait_until(lambda s: leg.clipboard.exists() and leg.clipboard.read_bytes() == AAA_BODY.encode(),
                       "the clipboard sink holding exactly task 1's result", timeout=10)
        tui.send(ESC)
        tui.wait_until(lambda s: _tab_shows(s, rows, 1), "the Tasks tab back", timeout=10)
        tui.send(ESC)
        tui.wait_until(lambda s: _frame(s) is None, "Mission Control closed", timeout=10)

        log = tui.open_notification_log()
        listed = " ".join(harness.notification_log_rows(log))
        tui.close_notification_log()
        assert not any(text in listed for text in NOT_OFFERED), listed
        tui.wait_for_notification("Copied result", mark, severity="Success")
        _assert_wire(leg, _wire_plan(leg, titles))


def test_scene_cancel_plan_confirm_then_n_keeps_the_held_plan_running(tmp_path, monkeypatch):
    """Replaces ``test_cancel_during_execution`` on its active path (no race into a notice).

    Task 1 is a real Bash shell held on a test-owned FIFO. The tab's rail offers Pause and
    Cancel plan for the running row; `x` raises the product's own ``Decision: Cancel plan``
    card (rail ``[y] Cancel all  [n] Keep running``) after its inert window; `n` closes it with the
    shell still alive, the gate unreleased, no new request, no cancellation notice and the row still
    Running. Releasing the gate then lets both tasks complete.
    """
    titles = ["Print aaa", "Print bbb"]

    def executors(gate):
        return [("Now executing task 1", "tool_use", _bash_call(gate)),
                (gate.tail, "end_turn", _text(AAA_BODY)),
                ("Now executing task 2", "end_turn", _text(BBB_BODY))]

    with _plan_leg(tmp_path, monkeypatch, "cancel", "T64", titles, executors, "AAA-TAIL") as leg:
        tui, gate = leg.tui, leg.gate
        _propose_and_approve(leg)
        tui.wait_until(lambda s: gate.read_pid() is not None, "task one's shell blocked on its gate", timeout=12)
        pid = gate.pid
        rows = {1: (RUNNING, titles[0]), 2: (PENDING, titles[1])}
        _open_tasks(tui)
        screen = tui.wait_until(lambda s: _tab_shows(s, rows, 1), "the live rows, task one running", timeout=15)
        rail = _rail(_frame(screen)[0])
        assert "Pause" in rail and "Cancel plan" in rail, rail

        tui.send("x")
        _open_cancel_card(tui)
        assert _alive(pid) and not gate.completed.exists()
        tui.send("n")
        screen = tui.wait_until(lambda s: "Decision: Cancel plan" not in s and _tab_shows(s, rows, 1),
                                "the card gone and the tab back with task one still running", timeout=15)
        assert "Plan cancelled" not in screen, screen
        assert _alive(pid) and not gate.completed.exists()
        assert [row["turn"] for row in _turn_rows(leg.stub)] == [1, 2, 3]

        tui.send(ESC)
        tui.wait_until(lambda s: _frame(s) is None, "the tab closed", timeout=10)
        gate.release()
        _plan_summary(leg, 2, 2)
        assert gate.completed.exists() and "Plan cancelled" not in tui.get_screen_text()
        _assert_wire(leg, [(leg.prompt, 0), ("Plan proposed", 1), ("Now executing task 1: Print aaa.", 0),
                           ("AAA-TAIL", 1), ("Now executing task 2: Print bbb.", 0)])


def test_scene_cancel_plan_on_a_completed_plan_is_refused_with_an_info_notice(tmp_path, monkeypatch):
    """True completed-plan refusal: the palette's cancel-plan action (the only reachable route
    once the tab's `x` is inert) raises no card, answers with the Info notice
    ``No active plan to cancel.`` and sends no request."""
    titles = ["Print aaa", "Print bbb"]
    with _plan_leg(tmp_path, monkeypatch, "refuse", "T64", titles, _two_done) as leg:
        tui = leg.tui
        _propose_and_approve(leg)
        _plan_summary(leg, 2, 2)
        mark = tui.notification_mark()
        tui.send(CTRL_P)
        tui.wait_until(lambda s: "Command Palette" in s, "the command palette", timeout=10)
        query = "cancel-plan"
        for end in range(1, len(query) + 1):
            tui.send(query[end - 1])
            tui.wait_until(lambda s, p="> " + query[:end]: any(p in row for row in s.split("\n")),
                           f"palette query {query[:end]!r}", timeout=10)
        screen = tui.wait_until(lambda s: "!cancel-plan" in s, "the cancel-plan entry listed", timeout=10)
        rows = [row.strip().strip("│").strip() for row in screen.split("\n")]
        asked = next(i for i, row in enumerate(rows) if row.startswith("> " + query))
        assert "cancel-plan" in next(row for row in rows[asked + 1:] if row), screen
        tui.send(ENTER)
        tui.wait_for_notification("No active plan to cancel", mark, severity="Info")
        screen = tui.get_screen_text()
        assert "Decision:" not in screen and _frame(screen) is None, screen
        _assert_wire(leg, _wire_plan(leg, titles))
