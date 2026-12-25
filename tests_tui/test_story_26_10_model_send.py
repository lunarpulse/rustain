"""Story 26.10 slice S2: what my agent sent, through the real front doors.

Everything here is the shipped binary, as in the 26.3 witness (two fresh workspaces with a
daemon each, paired through the real ceremony, the control centre's TUI in PTYs). hq's *model*
sends to its paired agent through the registered `converse_with_peer` tool (the scripted
provider calls it; the writer answers the tool's permission card). srv's profile holds what
arrives, so the sender's writer reads, on its own surface and without opening anything:

* one Stage line, `agent -> <peer> [steer] <state> <age>`, that follows the send;
* one notice per outcome that matters: `held` when srv holds it, `refused` when srv's
  writer discards the next one (a warning);
* and a second, read-only attachment of the same daemon (a mirror) shows neither the line
  nor any notice: the read is for the current writer only.

Not witnessed here: a second paired peer sending a message with the same ID (the keying by
peer and message is a unit case in `conversation_ui::tests`), and a standalone front, which
never polls because model sends exist only on the daemon.

Run by hand (the `native_nightly` lane):
`env -u TMPDIR RUSTAIN_TUI_BINARY=<p2p debug binary> python -m pytest tests_tui/test_story_26_10_model_send.py -q`
"""
from __future__ import annotations

import time

import pytest

from test_story_26_2_pairing import MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root  # noqa: F401
from test_story_26_3_conversation import (
    ConversationScenario, _agent_turn, _answer_cards, _model_calls, _open_held_card, _reseat_scene,
    _says, _text_turn, _tool_turn, _typed,
)
from test_story_27_1_sessions import _log_details, _notice


def _stage(tui, alias, state, what):
    """The Stage line for the model's newest send, once it says `state`."""
    return _says(tui, f"agent -> {alias} [steer] {state}", what, 60)


@MARK
@pytest.mark.timeout(480)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_a_model_send_shows_one_stage_line_and_one_notice_per_outcome(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-10-model-send-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_agent_turn("Noted.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    monkeypatch.setattr(ConversationScenario, "accept", "hold")
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        srv_alias = run.alias(run.srv)
        _reseat_scene(run, {
            "hq": {"turns": [
                _tool_turn("ASK-ONE", "converse_with_peer", {
                    "peer": srv_alias, "intent": "text", "mode": "steer",
                    "text": "note one: the disk is fine"}),
                _text_turn("Handed over", "Sent note one."),
                _tool_turn("ASK-TWO", "converse_with_peer", {
                    "peer": srv_alias, "intent": "text", "mode": "steer",
                    "text": "note two: never mind"}),
                _text_turn("Handed over", "Sent note two."),
            ]},
            "srv": {"turns": [_agent_turn("Noted.")]},
        })
        hq_tui = run.front(run.hq, True, "hq-writer")
        mirror = run.front(run.hq, True, "hq-mirror")  # the writer slot is taken: read-only
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        asked, last = [], {}

        # 1. hq's operator gives its agent the task; the tool's permission card is the writer's.
        _typed(hq_tui, "ASK-ONE tell srv the disk is fine")
        hq_tui.send("\r")
        _says(hq_tui, "Permission converse_with_peer", "hq's permission card", 60)
        _press_until(hq_tui, "y", lambda screen: "Permission converse_with_peer" not in screen,
                     "allow the send once")
        # srv's writer answers the standing consent, then the message is held on its card.
        _wait(lambda: (_answer_cards(evidence, asked, last, "srv", srv_tui),
                       "Needs you (1)" in " ".join(_screen_of(srv_tui).split())
                       and "Decision:" not in _screen_of(srv_tui))[1],
              "srv's held message counted", 90)
        # 2. The sender's writer reads it without opening anything: the Stage line, then the
        # one notice for the outcome `held`.
        stage = _stage(hq_tui, srv_alias, "held", "hq's Stage line for the held send")
        (evidence / "hq.stage-held.screen.txt").write_text(stage)
        held = _notice(hq_tui, f"to {srv_alias} [steer]: held", "the held notice",
                       evidence=evidence, name="hq.notice-held.txt")
        assert held.count("Your agent's message") == 1, held
        # 3. The mirror (read-only) shows neither.
        shown = " ".join(_screen_of(mirror).split())
        assert "agent -> " not in shown, shown
        mirror_notes = _log_details(mirror)
        (evidence / "hq-mirror.notices.txt").write_text("\n".join(mirror_notes))
        assert not any("Your agent's message" in text for text in mirror_notes), mirror_notes
        assert not _model_calls(evidence, "srv"), "a held message reached srv's model"

        # 4. srv's writer lets it through: the Stage line follows to `admitted`.
        card = _open_held_card(srv_tui, "the first message")
        (evidence / "srv.held-card.screen.txt").write_text(card)
        _press_until(srv_tui, "y", lambda screen: "Decision: Peer message" not in screen,
                     "let the first message through")
        _wait(lambda: _model_calls(evidence, "srv"), "srv's request after the release", 90)
        _stage(hq_tui, srv_alias, "admitted", "hq's Stage line after the release")
        _says(hq_tui, "Sent note one.", "hq's first turn finishing", 60)

        # 5. A second send: srv's writer discards it; the sender's writer gets one warning.
        _typed(hq_tui, "ASK-TWO tell srv never mind")
        hq_tui.send("\r")
        _says(hq_tui, "Permission converse_with_peer", "hq's permission card again", 60)
        _press_until(hq_tui, "y", lambda screen: "Permission converse_with_peer" not in screen,
                     "allow the second send once")
        _open_held_card(srv_tui, "the second message")
        _press_until(srv_tui, "n", lambda screen: "Decision: Peer message" not in screen,
                     "discard the second message")
        refused = _notice(hq_tui, f"to {srv_alias} [steer]: refused", "the refused notice",
                          evidence=evidence, name="hq.notice-refused.txt")
        assert "Your agent's message" in refused
        assert len(_model_calls(evidence, "srv")) == 1, "a discarded message reached srv's model"
        mirror_notes = _log_details(mirror)
        assert not any("Your agent's message" in text for text in mirror_notes), mirror_notes
        # One notice per outcome: the held notice was not repeated by the later polls.
        everything = _log_details(hq_tui, limit=12)
        (evidence / "hq.notices.txt").write_text("\n".join(everything))
        assert sum("to %s [steer]: held" % srv_alias in text for text in everything) == 1, everything
        assert sum("to %s [steer]: refused" % srv_alias in text for text in everything) == 1, everything
