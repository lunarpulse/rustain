"""Story 26.4 slice S3: saying to and stopping the watched agent, through the real front doors.

Two fresh workspaces with a daemon each (srv and hq), paired through the real ceremony, and the
control centre's attached TUI in a PTY on both. srv's writer mints a control link in the `/share`
door (the second press of `w` is the consent), hq's writer pastes it, and the session reader
opens with the Say field (`s`) and the stop (`x` then `y`).

What is witnessed: a control link is minted by a second press and the reader says CONTROL; a Say
in steer, queue and interrupt, and its receipts in the receipt's words; a Say srv's policy holds
reads `held` and never success; an interrupt is refused in words without srv's `can_interrupt`
and stops the running step with it; `x` then `y` stops exactly the turn that was running, and
nothing starts after it; a view link refuses both, in words; a revoked control link ends the
reader. 80x24 and 60x16.

What these cases cannot show, and where it is proved instead: a stop that names a turn already
over (a stale confirmation), a forged stop from a view link, a stop with sharing off or with the
link ended, are in `daemon::share_compose::tests` and
`daemon::server::turn_interrupt::guest::tests`; the role and turn rules of the holder are in
`share::holder::tests`.

Run by hand (the `native_nightly` lane): `cd tests_tui && python -m pytest test_story_26_4_control.py -q`
"""
from __future__ import annotations

import json
import time

import pytest

from test_story_26_2_pairing import (
    MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root,  # noqa: F401
)
from test_story_26_3_conversation import (
    ConversationScenario, _answer_cards, _model_calls, _says, _text_turn, _typed,
)
from test_story_26_10_interrupt import MARKER, _slow_step
from test_story_26_4_issuer import _open_door
from test_story_26_4_view import LINK_RE, _flat, _mint_link, _paste, _share_on

VIEW_ONLY_KEY = "This link is view only: it cannot say anything to the session or stop it."


def _mint_control_link(tui, evidence, name):
    """srv's door: the first press of `w` says what a control link lets its holder do and mints
    nothing; the second press mints it, and the link is read off the screen."""
    _open_door(tui)
    tui.send("w")
    first = _says(tui, "whoever holds it can say things", "the control disclosure", 30)
    assert "Press w again to mint it" in _flat_of(first)
    assert LINK_RE.search("".join(first.split())) is None, "the first press minted a link"
    (evidence / f"{name}.control-disclosure.screen.txt").write_text(first)
    tui.send("w")
    screen = _says(tui, "It is shown once", "the minted control link", 45)
    rows = [line.strip().strip("│").strip() for line in screen.splitlines() if "│" in line]
    found = LINK_RE.search("".join(rows))
    assert found, screen
    (evidence / f"{name}.control-minted.screen.txt").write_text(LINK_RE.sub("<link>", screen))
    tui.send("\x1b")
    time.sleep(0.5)
    return found.group(0)


def _flat_of(screen):
    return " ".join(screen.split())


class Control:
    """Both writers attached, sharing on at both hosts, a control link minted on srv and pasted
    on hq, and the reader live and saying CONTROL."""

    def __init__(self, run, evidence, kind="control"):
        self.run, self.evidence = run, evidence
        self.asked, self.last = [], {}
        self.srv = run.front(run.srv, True, "srv-writer")
        self.hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        _share_on(self.hq)
        _share_on(self.srv)
        if kind == "control":
            self.link = _mint_control_link(self.srv, evidence, "srv")
        else:
            self.link = _mint_link(self.srv, evidence, "srv")
        _paste(self.hq, self.link)
        screen = _says(self.hq, "Live.", "the reader live", 90)
        (evidence / "hq.live.screen.txt").write_text(screen)
        words = "CONTROL" if kind == "control" else "VIEW ONLY"
        assert words in _flat_of(screen), screen

    def say(self, text, tabs=0):
        """Open the Say field, choose the delivery with `tabs` presses of Tab, type and send."""
        self.hq.send("s")
        _says(self.hq, "Say (", "the Say field", 30)
        for _ in range(tabs):
            self.hq.send("\t")
            time.sleep(0.3)
        _typed(self.hq, text)
        time.sleep(0.3)
        self.hq.send("\r")

    def looking(self, done):
        _answer_cards(self.evidence, self.asked, self.last, "srv", self.srv)
        return done()


def _peer_turn(text):
    return _text_turn("A message from a paired peer", text)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_a_control_link_needs_a_second_press_and_a_say_srvs_policy_holds_reads_held(
        monkeypatch, short_root, width, height):
    """The default policy asks srv's writer for consent and holds an unlisted peer's message.
    hq's Say is handed over, then reads `held` and never anything that sounds like success;
    srv's model is not called; the delivery choice cycles steer, queue, interrupt and never
    offers hold."""
    binary = _binary()
    evidence = _evidence(f"26-4-control-held-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_peer_turn("never asked")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Control(run, evidence)
        watch.hq.send("s")
        field = _says(watch.hq, "Say (steer", "the Say field at steer", 30)
        (evidence / "hq.say-steer.screen.txt").write_text(field)
        watch.hq.send("\t")
        _says(watch.hq, "queue:", "the Say field at queue", 30)
        watch.hq.send("\t")
        interrupt = _says(watch.hq, "interrupt:", "the Say field at interrupt", 30)
        assert "hold" not in _flat_of(interrupt).replace("holder", "").split("Say (")[-1].lower()
        watch.hq.send("\t")
        _says(watch.hq, "Say (steer", "the choice wraps to steer", 30)
        _typed(watch.hq, "please look at the logs")
        watch.hq.send("\r")
        # srv's policy knows no such peer: its writer is first asked for consent, and until that
        # is answered hq's receipt is honest about what it has confirmed (nothing).
        _says(watch.srv, "Peer consent", "srv's consent card", 60)
        parked = _says(watch.hq, "Your last message: unknown(nothing confirmed)",
                       "the receipt before the consent is answered", 60)
        (evidence / "hq.awaiting-consent.screen.txt").write_text(parked)
        _press_until(watch.srv, "y", lambda screen: "Peer consent" not in screen, "allow the consent")
        # The receipt had turned unknown while the card waited, so the evidence that follows is
        # shown as later: it reads held, and a held message never reads as success.
        held = _says(watch.hq, "Your last message: later: held",
                     "the Say reads held", 90)
        (evidence / "hq.held.screen.txt").write_text(held)
        flat = _flat_of(held)
        for success in ("Your last message: admitted", "Your last message: answered",
                        "Your last message: queued"):
            assert success not in flat
        time.sleep(2.0)
        assert not _model_calls(evidence, "srv"), "a held message started srv's model"


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_steer_and_queue_reach_srvs_agent_and_an_interrupt_without_permission_is_refused(
        monkeypatch, short_root, width, height):
    """srv accepts hq's messages but does not let it interrupt. A steered Say and a queued Say
    each reach srv's agent as a labelled peer block with its own mode and read `admitted`; an
    interrupt is refused in the receipt's words and starts no model call."""
    binary = _binary()
    evidence = _evidence(f"26-4-control-modes-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_peer_turn("Took the steer."), _peer_turn("Took the queue.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Control(run, evidence)

        watch.say("steer this one")
        _wait(lambda: watch.looking(lambda: len(_model_calls(evidence, "srv")) >= 1),
              "srv's first request", 120)
        steered = _says(watch.hq, "Your last message: admitted", "the steer admitted", 90)
        (evidence / "hq.steer-admitted.screen.txt").write_text(steered)
        _says(watch.srv, "Took the steer.", "srv's agent answering the steer", 90)

        watch.say("queue this one", tabs=1)
        _wait(lambda: watch.looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 120)
        _says(watch.srv, "Took the queue.", "srv's agent answering the queue", 90)

        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        assert "mode Steer" in rows[0]["peer_blocks"][0]["header"], rows[0]
        assert "mode Queue" in rows[1]["peer_blocks"][0]["header"], rows[1]

        # The delivery choice stays where it was left (queue): one more press is interrupt.
        watch.say("interrupt this one", tabs=1)
        refused = _says(watch.hq, "interrupt is not permitted", "the interrupt refused in words", 90)
        (evidence / "hq.interrupt-refused.screen.txt").write_text(refused)
        time.sleep(2.0)
        assert len(_model_calls(evidence, "srv")) == 2, "a refused interrupt reached the model"


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_an_interrupt_with_srvs_permission_stops_the_running_step_and_arrives_next(
        monkeypatch, short_root, width, height):
    """srv's profile sets `can_interrupt = true`: hq's interrupting Say cancels the running tool
    step (its marker never appears) and is srv's next request."""
    binary = _binary()
    evidence = _evidence(f"26-4-control-interrupt-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_slow_step(12), _peer_turn("Took the interruption.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "interrupts_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Control(run, evidence)
        _typed(watch.srv, "Check the disk now.")
        watch.srv.send("\r")
        _wait(lambda: watch.looking(lambda: any("tool permission" in line for line in watch.asked)),
              "srv's tool permission card, allowed", 90)
        _says(watch.hq, "The agent is running a turn.", "hq seeing the running turn", 60)
        watch.say("stop that and look at /var", tabs=2)
        _wait(lambda: watch.looking(lambda: len(_model_calls(evidence, "srv")) >= 2),
              "srv's second request", 120)
        rows = _model_calls(evidence, "srv")
        (evidence / "srv.model-rows.json").write_text(json.dumps(rows, indent=1))
        assert "mode Interrupt" in rows[1]["peer_blocks"][0]["header"], rows[1]
        assert rows[1]["tool_results"] == 0, "the cancelled step's result reached the model"
        _says(watch.hq, "Your last message: admitted", "the interrupt admitted", 90)
        _says(watch.srv, "Took the interruption.", "srv's turn finishing", 60)
        time.sleep(13.0)
        assert not (run.srv.ws / MARKER).exists(), "the cancelled step ran to completion"


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_x_then_y_stops_exactly_the_running_turn_and_nothing_starts_after_it(
        monkeypatch, short_root, width, height):
    """srv's agent is inside a slow tool step. hq's `x` asks, nothing stops until `y`; `y` cancels
    that turn (its marker never appears, its result never reaches a model), srv's model makes no
    further request, and a second `x` finds no turn to stop."""
    binary = _binary()
    evidence = _evidence(f"26-4-control-stop-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_slow_step(12), _text_turn("stepdone", "must not be asked")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Control(run, evidence)
        _says(watch.hq, "Live.", "the reader live", 30)
        watch.hq.send("x")
        idle = _says(watch.hq, "nothing to stop", "an idle agent has nothing to stop", 30)
        assert "Stop the turn" not in _flat_of(idle)

        _typed(watch.srv, "Check the disk now.")
        watch.srv.send("\r")
        _wait(lambda: watch.looking(lambda: any("tool permission" in line for line in watch.asked)),
              "srv's tool permission card, allowed", 90)
        running = _says(watch.hq, "The agent is running a turn.", "hq seeing the running turn", 60)
        (evidence / "hq.running.screen.txt").write_text(running)

        watch.hq.send("x")
        asked = _says(watch.hq, "Stop the turn the agent is running now?", "the stop confirmation", 30)
        (evidence / "hq.stop-asked.screen.txt").write_text(asked)
        time.sleep(1.5)
        assert not (run.srv.ws / MARKER).exists()
        assert "The agent is running a turn." in _flat_of(_screen_of(watch.hq)), "x alone stopped it"
        watch.hq.send("y")
        _wait(lambda: watch.looking(lambda: "The agent is running a turn." not in _flat(watch.hq)),
              "the turn over on hq's reader", 60)
        (evidence / "hq.stopped.screen.txt").write_text(_screen_of(watch.hq))
        # A stop from another machine is never silent on srv: its writer is told which host.
        told = _says(watch.srv, "link stopped the agent's turn",
                     "srv's writer told of the stop", 60)
        (evidence / "srv.stop-notice.screen.txt").write_text(told)
        calls = _model_calls(evidence, "srv")
        time.sleep(15.0)
        assert not (run.srv.ws / MARKER).exists(), "the stopped step ran to completion"
        assert len(_model_calls(evidence, "srv")) == len(calls) == 1, "a model call followed the stop"

        watch.hq.send("x")
        _says(watch.hq, "nothing to stop", "no turn left to stop", 30)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_a_view_link_refuses_saying_and_stopping_in_words(monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-control-view-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_peer_turn("never asked")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Control(run, evidence, kind="view")
        for key in ("s", "x"):
            watch.hq.send(key)
            screen = _says(watch.hq, "This link is view only", f"{key} refused in words", 30)
            assert "Say (" not in _flat_of(screen)
            assert "Stop the turn" not in _flat_of(screen)
            (evidence / f"hq.view-{key}.screen.txt").write_text(screen)
        time.sleep(1.5)
        assert not _model_calls(evidence, "srv"), "a view link reached srv's model"


@MARK
@pytest.mark.timeout(900)
def test_revoking_a_control_link_ends_the_reader_and_the_old_link_opens_nothing(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-control-revoke-")
    ConversationScenario.turns = {"srv": []}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        watch = Control(run, evidence)
        _open_door(watch.srv)
        watch.srv.send("x")
        time.sleep(0.8)
        watch.srv.send("x")
        ended = _says(watch.hq, "Ended: the host revoked this link.", "hq's reader ended", 90)
        (evidence / "hq.ended.screen.txt").write_text(ended)
        # An ended reader takes no Say and no Stop: the keys answer for themselves, nothing is
        # handed over, and the turn is not shown as running.
        for key in ("s", "x"):
            watch.hq.send(key)
            off = _says(watch.hq, "Input is off.", f"{key} refused on an ended reader", 30)
            assert "handed over" not in _flat_of(off) and "Say (" not in _flat_of(off)
            (evidence / f"hq.ended-{key}.screen.txt").write_text(off)
        time.sleep(1.0)
        assert "handed over" not in _flat(watch.hq)
        watch.hq.send("\x1b")
        time.sleep(0.5)
        _paste(watch.hq, watch.link)
        again = _says(watch.hq, "no longer opens anything", "the old link opens nothing", 90)
        (evidence / "hq.old-link.screen.txt").write_text(LINK_RE.sub("<link>", again))
