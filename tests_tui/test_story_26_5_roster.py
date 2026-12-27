"""Story 26.5: the control centre's roster of remote agents, through the real front doors.

The shipped binary on two fresh workspaces with a daemon each (srv and hq), paired through the
real ceremony, and the attached TUI in a PTY on both. Nothing is injected into TuiState.

What is witnessed (80x24):

* a paired server agent that reports it is *blocked on a permission* is shown as waiting, never as
  something to answer: no count, and ``Ctrl+X j`` says nothing needs the operator;
* a dialog srv really offers over a control link (the 26.4 dialogs option) is the one thing
  that puts srv under NEEDS YOU, and ``Ctrl+X j`` opens that exact card on hq;
* an ask srv's agent puts to hq's operator reaches hq without a pull, ``Ctrl+X j`` opens it, and
  the answer reaches srv.

Run by hand (the ``native_nightly`` lane):
``cd tests_tui && RUSTAIN_TUI_BINARY=<debug relay-server,p2p binary> python -m pytest test_story_26_5_roster.py -q``
"""
from __future__ import annotations

import re
import time

import pytest

from test_story_26_2_pairing import (  # noqa: F401
    MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root,
)
from test_story_26_3_conversation import (
    ConversationScenario, _agent_turn, _answer_cards, _reseat_scene, _says, _text_turn,
    _tool_turn, _typed, peer_id_of_endpoint,
)
from test_story_26_4_control import _flat_of
from test_story_26_4_dialogs import Dialogs, _call, _prose

CTRL_X_J = "\x18j"
CTRL_X_S = "\x18s"
CTRL_X_ENTER = "\x18\r"


def _session_of(world):
    """The session name srv reports under: its workspace directory's name, as the daemon cleans it."""
    return re.sub(r"[^A-Za-z0-9_.:-]", "-", world.ws.name)[:48]


def _status_on(run):
    """The owners' own switches: srv reports its session to hq, hq collects it (off by default)."""
    srv_config = run.srv.env["RUSTAIN_CONFIG_DIR"] + "/config.toml"
    hq_config = run.hq.env["RUSTAIN_CONFIG_DIR"] + "/config.toml"
    session = _session_of(run.srv)
    with open(srv_config, "a") as out:
        out.write(f'\n[[roster_status.report]]\npeer = "{peer_id_of_endpoint(run.hq_id)}"\n'
                  f'session = "{session}"\n')
    with open(hq_config, "a") as out:
        out.write(f'\n[[roster_status.collect]]\npeer = "{peer_id_of_endpoint(run.srv_id)}"\n'
                  f'session = "{session}"\n')


def _agents_tab(tui):
    tui.send(CTRL_X_S)
    return _says(tui, "remote", "hq's Agents tab with srv's row", 60)


@MARK
@pytest.mark.timeout(900)
def test_a_blocked_report_alone_is_waiting_and_there_is_nothing_to_jump_to(monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-5-blocked-")
    ConversationScenario.turns = {"srv": [
        _call("blocked.txt"), _text_turn("Permission denied by user", "Stopped."),
    ]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        _status_on(run)
        srv = run.front(run.srv, True, "srv-writer")
        hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        row = _agents_tab(hq)
        (evidence / "hq.agents-before.screen.txt").write_text(row)
        # srv's agent asks its own writer for a permission nobody is offered: a status, no card.
        _typed(srv, "Run it please")
        srv.send("\r")
        blocked = _says(hq, "waiting for its operator", "hq row for srv waiting for its operator", 90)
        (evidence / "hq.agents-blocked.screen.txt").write_text(blocked)
        flat = _flat_of(blocked)
        assert "remote" in flat and "NEEDS YOU" not in flat, flat
        hq.send("\x1b")
        time.sleep(0.8)
        hq.send(CTRL_X_J)
        told = _says(hq, "Nothing needs you", "the jump saying there is nothing", 30)
        (evidence / "hq.jump-nothing.screen.txt").write_text(told)
        assert "Decision:" not in _flat_of(told), "a blocked report opened a card"
        assert not (run.srv.ws / "blocked.txt").exists()
        srv.send("\x1b")


@MARK
@pytest.mark.timeout(900)
def test_a_dialog_srv_really_offers_is_the_one_thing_that_needs_hq_and_the_jump_opens_it(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-5-offer-")
    ConversationScenario.turns = {"srv": [
        _call("offered.txt"), _text_turn("Permission denied by user", "Done."),
    ]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        _status_on(run)
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        _says(watch.hq, "waits for your answer", "the offer reaching hq's reader", 90)
        # hq's operator looks elsewhere (the Agents tab) with the link still open. Closing the
        # reader would end the grant, and with it every dialog srv offered: nothing could be
        # answered and nothing would need hq.
        watch.hq.send(CTRL_X_S)
        time.sleep(0.8)
        needs = _says(watch.hq, "Needs you", "hq's cue that something needs it", 60)
        (evidence / "hq.needs-you.screen.txt").write_text(needs)
        watch.hq.send(CTRL_X_J)
        card = _says(watch.hq, "offered.txt", "the exact offered call", 60)
        (evidence / "hq.jump-card.screen.txt").write_text(card)
        flat = _flat_of(card)
        assert "Write" in flat and "offered.txt" in flat, flat
        assert not (run.srv.ws / "offered.txt").exists(), "nothing ran before anyone decided"
        watch.answer_on_hq("n", "denied")
        _wait(lambda: not (run.srv.ws / "offered.txt").exists(), "the denied call not running", 20)


@MARK
@pytest.mark.timeout(900)
def test_an_ask_to_hqs_operator_finds_hq_the_jump_opens_it_and_the_answer_reaches_srv(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-5-ask-")
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    ConversationScenario.turns = {}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        to_hq = run.alias(run.hq)
        _reseat_scene(run, {
            "srv": {"turns": [
                _tool_turn("Ask hq whether", "converse_with_peer",
                           {"intent": "ask_operator", "peer": to_hq,
                            "text": "Can the weekly digest go out today?"}),
                _text_turn("Handed over", "I asked hq."),
                _text_turn("Yes, send the weekly digest today.", "hq said yes."),
            ]},
            "hq": {"turns": [_agent_turn("unused")]},
        })
        srv = run.front(run.srv, True, "srv-writer")
        hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        _typed(hq, "Remind me to check the digest figures")
        _typed(srv, "Ask hq whether the weekly digest can go out today.")
        srv.send("\r")
        asked, last = [], {}

        def hq_cue():
            # srv is a new sender to hq: hq's operator first decides the sender consent (the
            # product's card, answered as a person would), then the ask arrives. The consent
            # card also says "Needs you" (^X q); the roster's ask is the cue that names the jump.
            screen = _screen_of(hq)
            if "^X j next" in _prose(screen):
                return True
            if "Decision: Peer consent" in screen and time.monotonic() - last.get("hq", 0.0) > 0.7:
                asked.append("hq: peer consent card -> a")
                hq.send("a")
                last["hq"] = time.monotonic()
            elif "Needs you (1) ^X q" in screen and "Decision:" not in screen \
                    and time.monotonic() - last.get("hq", 0.0) > 0.7:
                asked.append("hq: open the decision queue")
                hq.send("\x18q\r")
                last["hq"] = time.monotonic()
            return False

        _wait(lambda: (_answer_cards(evidence, asked, last, "srv", srv), hq_cue())[1],
              "hq telling its operator that srv asks", 120)
        (evidence / "hq.needs-you.screen.txt").write_text(_screen_of(hq))
        hq.send(CTRL_X_J)
        opened = _says(hq, "Can the weekly digest go out today?", "the ask opened on hq", 60)
        (evidence / "hq.ask-open.screen.txt").write_text(opened)
        time.sleep(0.8)  # a frame ignores keys for its first 500 ms, as every frame does
        _typed(hq, "Yes, send the weekly digest today.")
        _says(hq, "> Yes, send the weekly digest today.", "the reply in the field", 30)
        hq.send(CTRL_X_ENTER)
        # hq is a new sender to srv too: srv's operator decides that consent as a person would.
        _wait(lambda: (_answer_cards(evidence, asked, last, "srv", srv),
                       "hq said yes." in " ".join(_screen_of(srv).split()))[1],
              "srv's agent reading the answer", 120)
        _says(hq, "Remind me to check the digest figures", "hq's half-typed note still there", 60)
