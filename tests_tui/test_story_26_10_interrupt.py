"""Story 26.10 slice S1: a permitted interrupt between paired agents, through the real front doors.

Everything here is the shipped binary, as in the 26.3 witness (two fresh workspaces with a
daemon each, paired through the real ceremony, the control centre's TUI in a PTY). What is
added is the receiver's own permission: `can_interrupt = true` in srv's operator profile.

What these cases prove, and what they cannot:

* The reachable crossings are witnessed here: an interrupt that arrives after the pairing
  was revoked, and an interrupt that is held until its signed validity has run out.
* The windows *between* a cancellation's selection and its commit cannot be hit in a real
  OS process; they are proved in-process, with the real receiver, scheduler and workspace
  authority, in `tests/conformance_26_3_slice4_scheduler_tool.rs` and
  `tests/conformance_26_3_review_point_2.rs` (RR-2610-1).

Run by hand (the `native_nightly` lane, about 14 minutes):
`cd tests_tui && .venv/bin/python -m pytest test_story_26_10_interrupt.py -q`
"""
from __future__ import annotations

import json
import re
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from test_story_26_2_pairing import MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root  # noqa: F401
from test_story_26_3_conversation import (
    ConversationScenario, _answer_cards, _cli_send, _model_calls, _open_held_card, _says,
    _text_turn, _tool_turn, _typed,
)

MARKER = "stepdone.marker"


def _cli_send_long(world, alias, body, *args, wait):
    """`rustain peer send` that may follow a held message past the shared helper's 60 s cap."""
    import subprocess
    return subprocess.run(
        [str(world.joined), "peer", "send", alias, *args, "--wait", wait], cwd=world.ws,
        env=world.env, input=body, capture_output=True, text=True, timeout=180)


def _slow_step(seconds):
    """srv's first model turn: a Bash step that outlives the interrupt, and says so when done."""
    return _tool_turn("Check the disk", "Bash", {
        # The marker is written by a grandchild (its own shell), so that only ending the whole
        # process group, not the direct child, keeps it from appearing.
        "command": f"sh -c 'sleep {seconds}; touch {MARKER}'; echo stepdone",
        "description": "wait, then say so"})


def _start_the_step(run, evidence, asked, last):
    """srv's writer gives its agent the task; the tool permission card is answered. Returns the
    srv front, with the step running."""
    srv_tui = run.front(run.srv, True, "srv-writer")
    time.sleep(1.0)

    def looking(done):
        _answer_cards(evidence, asked, last, "srv", srv_tui)
        return done()

    _typed(srv_tui, "Check the disk now.")
    srv_tui.send("\r")
    _wait(lambda: looking(lambda: _model_calls(evidence, "srv")), "srv's first request", 60)
    _wait(lambda: looking(lambda: any("tool permission" in line for line in asked)),
          "srv's tool permission card, allowed", 60)
    return srv_tui, looking


def _interrupt_from_hq(run, srv_alias, looking, wait):
    """hq's CLI sends `--mode interrupt` and follows it while srv's writer is answered."""
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(_cli_send, run.hq, srv_alias, "stop that and look at /var",
                              "--mode", "interrupt", wait=wait)
        _wait(lambda: looking(pending.done), "hq's CLI finishing", 150)
        return pending.result()


def _srv_marker(run):
    return run.srv.ws / MARKER


@MARK
@pytest.mark.timeout(420)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_a_permitted_interrupt_stops_the_running_step_and_the_message_arrives_next(
        monkeypatch, short_root, width, height):
    """AC2 through the real daemons: srv's profile sets `can_interrupt = true`; hq sends
    `--mode interrupt` while srv's turn is inside a slow tool step. The step is cancelled (its
    marker never appears and its result never reaches the model), srv's agent makes exactly two
    requests, and the second is the labelled peer block with `mode Interrupt`. hq's CLI follows
    the receipts up to `admitted`."""
    binary = _binary()
    evidence = _evidence(f"26-10-interrupt-permitted-{width}x{height}-")
    ConversationScenario.turns = {"srv": [
        _slow_step(12),
        _text_turn("A message from a paired peer", "Took the interruption.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "interrupts_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        srv_alias = run.alias(run.srv)
        asked, last = [], {}
        srv_tui, looking = _start_the_step(run, evidence, asked, last)
        sent = _interrupt_from_hq(run, srv_alias, looking, "20")
        text = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(text)
        _wait(lambda: looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 120)
        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        (evidence / "writer-actions.txt").write_text("\n".join(asked) + "\n")
        assert not any(row.get("desync") for row in rows)
        assert "A message from a paired peer" in rows[1]["last_user"], rows[1]
        (block,) = rows[1]["peer_blocks"]
        assert "mode Interrupt" in block["header"], block["header"]
        assert rows[1]["tool_results"] == 0, "the cancelled step's result reached the model"
        assert "stepdone" not in rows[1]["last_user"]
        assert "admitted" in text, text
        _says(srv_tui, "Took the interruption.", "srv's turn finishing", 60)
        assert len(_model_calls(evidence, "srv")) == 2
        # The cancelled step never ran to its end: past the time it would have taken, its
        # marker is still absent.
        time.sleep(13.0)
        assert not _srv_marker(run).exists(), "the cancelled step ran to completion"


@MARK
@pytest.mark.timeout(420)
def test_an_interrupt_without_the_receivers_permission_is_refused_and_the_step_finishes(
        monkeypatch, short_root):
    """AC2 default: srv's profile only accepts hq's messages (no `can_interrupt`). The CLI
    reports `interrupt is not permitted for you there`, the step finishes and its result is
    srv's second request, and the interrupting text never reaches the model."""
    binary = _binary()
    evidence = _evidence("26-10-interrupt-default-")
    ConversationScenario.turns = {"srv": [_slow_step(12), _text_turn("stepdone", "Finished the step.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "interrupts_allowed", False)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        srv_alias = run.alias(run.srv)
        asked, last = [], {}
        srv_tui, looking = _start_the_step(run, evidence, asked, last)
        sent = _interrupt_from_hq(run, srv_alias, looking, "15")
        text = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(text)
        _wait(lambda: looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 120)
        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        assert not any(row.get("desync") for row in rows)
        assert "interrupt is not permitted for you there" in text, text
        assert rows[1]["tool_results"] == 1 and "stepdone" in rows[1]["last_user"]
        assert "[peer message from" not in rows[1]["last_user"]
        assert "stop that and look" not in rows[1]["last_user"]
        _says(srv_tui, "Finished the step.", "srv's turn finishing", 60)
        assert len(_model_calls(evidence, "srv")) == 2
        assert _srv_marker(run).exists(), "the step was not allowed to finish"


@MARK
@pytest.mark.timeout(420)
def test_a_revoked_peers_interrupt_cancels_nothing_and_the_step_finishes(monkeypatch, short_root):
    """RR-263-36, revoke before arrival: srv permits interrupt, but its operator revokes the
    pairing while the step runs. hq's interrupt is not admitted, hq's CLI claims neither
    `admitted` nor `answered`, the step is untouched and srv's agent makes two requests, the
    second being the step's own result."""
    binary = _binary()
    evidence = _evidence("26-10-interrupt-revoked-")
    ConversationScenario.turns = {"srv": [_slow_step(12), _text_turn("stepdone", "Finished the step.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "interrupts_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        asked, last = [], {}
        srv_tui, looking = _start_the_step(run, evidence, asked, last)
        revoked = run.srv.run(["peer", "revoke", hq_alias])
        (evidence / "srv.revoke.txt").write_text(revoked.stdout + revoked.stderr)
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        sent = _interrupt_from_hq(run, srv_alias, looking, "10")
        text = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(text)
        assert "admitted" not in text and "answered" not in text, text
        _wait(lambda: looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 120)
        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        assert rows[1]["tool_results"] == 1 and "stepdone" in rows[1]["last_user"]
        assert "[peer message from" not in rows[1]["last_user"]
        _says(srv_tui, "Finished the step.", "srv's turn finishing", 60)
        assert len(_model_calls(evidence, "srv")) == 2
        assert _srv_marker(run).exists()


@MARK
@pytest.mark.timeout(420)
def test_a_held_interrupt_released_after_it_expired_is_refused_and_the_step_finishes(
        monkeypatch, short_root):
    """RR-263-36, expiry half, on the reachable path: srv holds (accept = hold) an interrupt
    from a permitted peer while a long step runs. srv's writer releases it only after its
    signed validity (60 s) has run out: the release is refused as expired, hq's CLI says so,
    the step is not cancelled and the message never reaches the model."""
    binary = _binary()
    evidence = _evidence("26-10-interrupt-expired-")
    ConversationScenario.turns = {"srv": [_slow_step(95), _text_turn("stepdone", "Finished the step.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "interrupts_allowed", True)
    monkeypatch.setattr(ConversationScenario, "accept", "hold")
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        srv_alias = run.alias(run.srv)
        asked, last = [], {}
        srv_tui, looking = _start_the_step(run, evidence, asked, last)
        with ThreadPoolExecutor(max_workers=1) as pool:
            sent_at = time.monotonic()

            def send_and_time():
                done = _cli_send_long(run.hq, srv_alias, "stop that and look at /var",
                                      "--mode", "interrupt", wait="150")
                return done, time.monotonic() - sent_at

            pending = pool.submit(send_and_time)
            # srv's writer is asked for the sender's standing consent first (answered as a person
            # would, from the queue: a streaming turn raises no card over its stream), then the
            # interrupt is held on its card.
            _wait(lambda: looking(lambda: any("peer consent" in line for line in asked)
                                  and "Peer consent" not in _screen_of(srv_tui)),
                  "srv's consent card, answered", 90)
            card = _open_held_card(srv_tui, "the interrupt")
            (evidence / "srv.held-card.screen.txt").write_text(card)
            # Past the 60 s frame limit the item has expired where it waits: the card goes by
            # itself (nothing is left to release), and the sender is told.
            _wait(lambda: looking(lambda: "Needs you" not in " ".join(_screen_of(srv_tui).split())
                                  and "Decision: Peer message" not in _screen_of(srv_tui)),
                  "the expired interrupt's card gone", 120)
            card_gone_after = time.monotonic() - sent_at
            _wait(lambda: looking(pending.done), "hq's CLI finishing", 170)
            sent, told_after = pending.result()
            text = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(text)
        # RR-2610-8, measured: when srv retired the held item and when its sender was told, both
        # in seconds after the send started (the signed validity is 60 s).
        (evidence / "timing.json").write_text(json.dumps(
            {"card_gone_after_s": round(card_gone_after, 1), "sender_told_after_s": round(told_after, 1)}))
        assert "expired" in text, text
        assert "admitted" not in text, text
        _wait(lambda: looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 150)
        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        assert rows[1]["tool_results"] == 1 and "stepdone" in rows[1]["last_user"]
        assert "[peer message from" not in rows[1]["last_user"]
        _says(srv_tui, "Finished the step.", "srv's turn finishing", 60)
        assert len(_model_calls(evidence, "srv")) == 2


@MARK
@pytest.mark.timeout(420)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_the_composer_says_the_receivers_profile_decides_for_an_interrupt(
        monkeypatch, short_root, width, height):
    """The Delivery row with `interrupt` chosen: the caveat says the receiving profile decides
    whether the running step is stopped, and no longer says that no peer can stop a step."""
    binary = _binary()
    evidence = _evidence(f"26-10-composer-{width}x{height}-")
    ConversationScenario.turns = {"srv": []}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        srv_alias = run.alias(run.srv)
        hq_tui = run.front(run.hq, True, "hq-writer")
        time.sleep(1.0)
        hq_tui.send(f"/talk {srv_alias}\r")
        _says(hq_tui, "spend not reported", "the thread header")
        _typed(hq_tui, "check the disk")
        hq_tui.send("\t")
        hq_tui.send("\x1b[C")  # Right: queue
        hq_tui.send("\x1b[C")  # Right: interrupt
        screen = _says(hq_tui, "(*) interrupt", "the Delivery choice moved to interrupt")
        (evidence / "hq.composer-interrupt.screen.txt").write_text(screen)
        flat = " ".join(screen.split())
        assert re.search(r"\( \) steer \( \) queue \(\*\) interrupt", flat), flat
        assert "no peer can stop a step" not in flat, flat
        # The row clips its middle on a narrow terminal and keeps the ends.
        assert ("profile" in flat) if width >= 80 else ("stops it" in flat and "policy decides" in flat), flat
