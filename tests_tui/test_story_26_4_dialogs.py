"""Story 26.4 slice S4: deciding srv's ordinary dialogs from a control link, through the real front
doors.

Two fresh workspaces with a daemon each (srv and hq), paired through the real ceremony, and the
attached TUI in a PTY on both. srv's writer turns sharing on and mints a control link **with the
dialogs option** (`d`, then `w` twice), hq's writer pastes it, and srv's agent asks for a tool
permission; hq's reader is offered the exact call.

What is witnessed (80x24 and 60x16): allow once runs the call, once, and the next call asks again;
deny does not run it; a dialog srv's own writer decides first closes hq's card and runs once;
an elevated call is never offered (hq reads a count and none of the call); a finite question is
answered by choice and srv's model gets the label; revoking the link closes the card and leaves
the call to srv's writer; a view link shows nothing of the call, only a count.

What these cases cannot show, and where it is proved instead: a call that changed since it was
offered, a fence lost between the answer and its effect, an answer of a foreign host or an old
generation, consent never offered, are in `domain::services::approval_guest_tests`,
`daemon::share_dialogs_tests` and `share::offers::tests`.

Run by hand (the `native_nightly` lane): `cd tests_tui && python -m pytest test_story_26_4_dialogs.py -q`
"""
from __future__ import annotations

import time

import pytest

from test_story_26_2_pairing import (
    MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root,  # noqa: F401
)
from test_story_26_3_conversation import (
    ConversationScenario, _answer_cards, _model_calls, _says, _text_turn, _tool_turn, _typed,
)
from test_story_26_4_control import _flat_of, _paste
from test_story_26_4_issuer import _open_door
from test_story_26_4_view import LINK_RE, _mint_link, _share_on

ELEVATED = "SENTINEL-ELEVATED-COMMAND-4c1e"
SIZES = [(80, 24), (60, 16)]
IDS = ["80x24", "60x16"]


def _prose(screen):
    """The words on a screen, without the frame and the line breaks."""
    return " ".join(screen.replace("│", " ").split())


def _mint_dialogs_link(tui, evidence, name):
    """srv's door: `d` chooses the dialogs option, the first `w` says what a control link does,
    the second mints it; the link is read off the screen."""
    _open_door(tui)
    tui.send("d")
    chosen = _says(tui, "may answer ordinary dialogs: yes", "the dialogs option chosen", 30)
    flat = _prose(chosen)
    # The door says what the option shows and allows, and does not say inputs are never shared.
    assert "exact input of each ordinary call" in flat, flat
    assert "never tool inputs" not in flat and "never shared" not in flat, flat
    (evidence / f"{name}.dialogs-chosen.screen.txt").write_text(chosen)
    tui.send("w")
    armed = _says(tui, "Press w again to mint it", "the control disclosure", 30)
    assert "a later turn raises after something it said" in _prose(armed), armed
    tui.send("w")
    screen = _says(tui, "It is shown once", "the minted link", 45)
    rows = [line.strip().strip("│").strip() for line in screen.splitlines() if "│" in line]
    found = LINK_RE.search("".join(rows))
    assert found, screen
    (evidence / f"{name}.dialogs-minted.screen.txt").write_text(LINK_RE.sub("<link>", screen))
    tui.send("\x1b")
    time.sleep(0.5)
    return found.group(0)


class Dialogs:
    """Both writers attached, sharing on at both hosts, a link minted on srv and pasted on hq."""

    def __init__(self, run, evidence, kind="dialogs"):
        self.run, self.evidence = run, evidence
        self.srv = run.front(run.srv, True, "srv-writer")
        self.hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        _share_on(self.hq)
        _share_on(self.srv)
        self.link = (_mint_dialogs_link(self.srv, evidence, "srv") if kind == "dialogs"
                     else _mint_link(self.srv, evidence, "srv"))
        _paste(self.hq, self.link)
        _says(self.hq, "Live.", "the reader live", 90)

    def ask_srv_agent(self, text="Run it please"):
        _typed(self.srv, text)
        self.srv.send("\r")

    def card_on_hq(self, words="Decision: Server", what="hq's server dialog card", timeout=90):
        """hq's card, opened with the reader's own Decide key."""
        def opened():
            screen = _screen_of(self.hq)
            flat = " ".join(screen.split())
            if words in flat:
                return screen
            if "waits for your answer" in flat and "Decision:" not in flat:
                self.hq.send("d")
            time.sleep(0.4)
            return None
        try:
            return _wait(opened, what, timeout)
        except AssertionError:
            for name, tui in (("hq", self.hq), ("srv", self.srv)):
                (self.evidence / f"{name}.at-timeout.screen.txt").write_text(_screen_of(tui))
            raise

    def answer_on_hq(self, key, name):
        """Press `key` like a person would, past the card's 500 ms inert window; the screen that
        follows is written down, and a card the host has closed is closed with Esc."""
        time.sleep(0.8)
        after = _press_until(
            self.hq, key, lambda screen: "Allow once" not in " ".join(screen.split())
            and "Choose" not in " ".join(screen.split()), f"hq's card taking {key}")
        (self.evidence / f"hq.{name}.screen.txt").write_text(after)
        return after

    def close_card(self):
        """A card whose offer the host has closed says so; Esc closes it."""
        _says(self.hq, "no longer pending", "the answered card closed by the host", 60)
        self.hq.send("\x1b")
        time.sleep(0.5)


def _told(tui, text, what, timeout=60):
    """The words, wherever they stand on the screen, in any case."""
    return _wait(lambda: _screen_of(tui) if text in _prose(_screen_of(tui)).lower() else None,
                 what, timeout)


def _call(path, expect="Run it please"):
    return _tool_turn(expect, "Write", {"file_path": path, "content": "made by srv's agent"})


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_allow_once_runs_the_call_once_and_the_next_call_asks_again_and_deny_does_not_run_it(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-decide-{width}x{height}-")
    ConversationScenario.turns = {"srv": [
        _call("first.txt"), _call("second.txt", "first.txt"),
        _text_turn("Permission denied by user", "That was everything."),
    ]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        card = watch.card_on_hq()
        (evidence / "hq.first-card.screen.txt").write_text(card)
        flat = _flat_of(card)
        assert "Write" in flat and "first.txt" in flat, "the exact call is shown"
        assert "[y] Allow once" in flat or "Allow once" in flat, flat
        assert not (run.srv.ws / "first.txt").exists(), "nothing ran before anyone decided"
        # 500 ms inert: a key at once is dropped, and nothing ran.
        watch.hq.send("y")
        time.sleep(0.2)
        assert not (run.srv.ws / "first.txt").exists()
        watch.answer_on_hq("y", "allowed")
        _wait(lambda: (run.srv.ws / "first.txt").exists(), "the allowed call running on srv", 60)
        toast = _told(watch.hq, "you allowed it once (control link)", "the toast after srv acted", 60)
        # The next call is a new dialog and asks again: allow-once is not a grant.
        watch.hq.send("\x1b")
        time.sleep(0.5)
        card = watch.card_on_hq(words="second.txt", what="the second call's card")
        assert "second.txt" in _flat_of(card)
        assert not (run.srv.ws / "second.txt").exists()
        watch.answer_on_hq("n", "denied")
        _told(watch.hq, "you denied it (control link)", "the toast for deny", 60)
        # srv's own cards for the two calls close with the word that they were decided elsewhere.
        _press_until(watch.srv, "\x1b", lambda screen: "Decision:" not in screen,
                     "srv's writer closing its stale cards")
        _says(watch.srv, "That was everything.", "srv's agent finishing", 90)
        # A decision made from another host is never silent on srv: its transcript says which
        # link decided which tool.
        screen = _screen_of(watch.srv)
        for _ in range(3):
            if "link allowed write once." in _prose(screen).lower():
                break
            watch.srv.send("\x1b[A")
            time.sleep(0.3)
            screen = _screen_of(watch.srv)
        told = _told(watch.srv, "link allowed write once.", "srv told which link allowed the call", 30)
        (evidence / "srv.allowed-notice.screen.txt").write_text(told)
        time.sleep(1.5)
        assert (run.srv.ws / "first.txt").exists()
        assert not (run.srv.ws / "second.txt").exists(), "a denied call ran"
        assert len(_model_calls(evidence, "srv")) == 3


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_a_dialog_srvs_own_writer_decides_first_closes_hqs_card_and_runs_once(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-elsewhere-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_call("elsewhere.txt"), _text_turn("elsewhere.txt", "Done.")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        watch.card_on_hq()
        # srv's own writer answers the same call.
        _says(watch.srv, "Permission", "srv's own permission card", 90)
        _press_until(watch.srv, "y", lambda screen: "Needs you › Permission" not in screen,
                     "srv's writer allowing it")
        _wait(lambda: (run.srv.ws / "elsewhere.txt").exists(), "the call running once", 60)
        closed = _says(watch.hq, "no longer pending", "hq's card closed by the host", 60)
        (evidence / "hq.closed-elsewhere.screen.txt").write_text(closed)
        assert "you allowed it once" not in _flat_of(closed), "a decision hq did not make was shown as its own"
        _says(watch.srv, "Done.", "srv's agent finishing", 90)
        assert len(_model_calls(evidence, "srv")) == 2


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_an_elevated_call_is_never_offered_and_hq_reads_only_the_count(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-elevated-{width}x{height}-")
    ConversationScenario.turns = {"srv": [
        _tool_turn("Run it please", "Bash", {"command": f"echo {ELEVATED}"}),
    ]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        _says(watch.srv, "Permission", "srv's own permission card for the elevated call", 90)
        counted = _says(watch.hq, "1 elevated", "hq's count", 60)
        (evidence / "hq.elevated-count.screen.txt").write_text(counted)
        flat = _flat_of(counted)
        assert "Decision: Server" not in flat, "an elevated call was offered"
        assert ELEVATED not in flat, "the call crossed"
        time.sleep(1.5)
        assert ELEVATED not in _flat_of(_screen_of(watch.hq))


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_a_finite_question_is_answered_by_choice_and_srvs_model_gets_the_label(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-question-{width}x{height}-")
    ConversationScenario.turns = {"srv": [
        _tool_turn("Run it please", "AskUserQuestion", {
            "question": "Which environment?",
            "choices": [{"id": "id-dev", "label": "Development"},
                        {"id": "id-prod", "label": "Production"}]}),
        _text_turn("Production", "Using production."),
    ]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        card = watch.card_on_hq(words="Which environment?", what="hq's question card")
        waiting = _told(watch.srv, "the agent's question waits for", "srv told the turn waits on hq", 60)
        (evidence / "srv.question-waits.screen.txt").write_text(waiting)
        (evidence / "hq.question.screen.txt").write_text(card)
        flat = _flat_of(card)
        assert "Development" in flat and "Production" in flat
        assert "id-prod" not in flat, "a server id was shown as the answer"
        time.sleep(0.8)
        watch.hq.send("\x1b[B")  # Down
        time.sleep(0.3)
        _press_until(watch.hq, "\r", lambda screen: "[Enter] Choose" not in " ".join(screen.split()),
                     "hq answering the question")
        _told(watch.hq, "you answered the question (control link)", "the toast", 60)
        _told(watch.srv, "link answered the agent's question.", "srv told who answered", 60)
        _says(watch.srv, "Using production.", "srv's agent got the label", 90)
        rows = _model_calls(evidence, "srv")
        assert len(rows) == 2, rows


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_revoking_the_link_closes_the_card_and_leaves_the_call_to_srvs_writer(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-revoke-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_call("revoked.txt"), _text_turn("revoked.txt", "Done.")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence)
        watch.ask_srv_agent()
        watch.card_on_hq()
        # srv's writer sets its own card aside (Esc: later) to reach the share door.
        _says(watch.srv, "Permission", "srv's own permission card", 90)
        time.sleep(0.8)
        watch.srv.send("\x1b")
        time.sleep(0.8)
        _open_door(watch.srv)
        watch.srv.send("x")
        time.sleep(0.8)
        watch.srv.send("x")
        closed = _says(watch.hq, "no longer pending", "hq's card closed with its link", 90)
        (evidence / "hq.revoked-card.screen.txt").write_text(closed)
        assert "Allow once" not in _flat_of(closed), "a card still offered the answer after its link ended"
        watch.hq.send("\x1b")
        ended = _says(watch.hq, "Ended: the host revoked this link.", "hq's reader ended", 90)
        (evidence / "hq.revoked.screen.txt").write_text(ended)
        time.sleep(1.0)
        assert not (run.srv.ws / "revoked.txt").exists(), "the call ran without anyone deciding"
        watch.srv.send("\x1b")
        time.sleep(0.5)
        # The call still waits for srv's writer, who opens its queue and allows it.
        asked, last = [], {}
        _wait(lambda: (_answer_cards(evidence, asked, last, "srv", watch.srv) or
                       (run.srv.ws / "revoked.txt").exists()),
              "the call running on srv's word", 90)
        assert any("tool permission" in line for line in asked), asked


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", SIZES, ids=IDS)
def test_a_view_link_shows_nothing_of_the_call_only_a_count(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-dialogs-view-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_call("viewed.txt")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Dialogs(run, evidence, kind="view")
        watch.ask_srv_agent()
        _says(watch.srv, "Permission", "srv's own permission card", 90)
        counted = _says(watch.hq, "1 ordinary", "hq's count", 60)
        (evidence / "hq.view-count.screen.txt").write_text(counted)
        flat = _flat_of(counted)
        assert "Decision: Server" not in flat and "viewed.txt" not in flat
        time.sleep(1.5)
        assert "viewed.txt" not in _flat_of(_screen_of(watch.hq))
        assert not (run.srv.ws / "viewed.txt").exists()
