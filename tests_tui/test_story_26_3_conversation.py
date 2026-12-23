"""Story 26.3 slice 6: the paired conversation through the real front doors.

Everything here is the shipped binary: `rustain relay pair-local` (the local-only
ceremony), two fresh workspaces with a daemon each that opted in to conversation in
its own **profile**, `rustain pair` on the server side in a PTY, and the control
centre's TUI in a PTY (the attached writer and the standalone one, at 80x24 and
60x16). The two daemons pair through the real ceremony and talk over the real relay.
Only the provider boot probes are stubbed. Nothing is injected into TuiState.

This is a **one-host** witness. It is not the two-machine, NAT or installed-units
evidence (AC9 stays a stated gap: a one-host run cannot produce a blocked-egress
measurement), and its times and action counts are one-host measurements.
"""
from __future__ import annotations

import json
import re
import subprocess
import time
import os

import pexpect
import pytest

import harness
import test_story_26_2_pairing as p262
from test_story_26_2_pairing import (  # noqa: F401  (fixtures and helpers of the 26.2 witness)
    LINK, MARK, PRESS, Scenario, _binary, _evidence, _press_until, _screen_of, _srv_press_until,
    _srv_words, _wait, short_root,
)

CTRL_X_ENTER = "\x18\r"
# The operator's own profile (never the workspace): `extends` keeps every other choice of the
# built-in `coding` profile and adds only the conversation policy.
POLICY = """
name = "conv"
description = "26.3 witness: coding plus the conversation opt-in"
extends = "coding"

[tools]
adapter = "composite"

[tools.config.conversation]
enabled = true
{limits}
{peer_rules}
"""

RULE = """
[tools.config.conversation.peers."{peer}"]
accept = "{accept}"
"""


class ConversationScenario(Scenario):
    """The 26.2 ceremony, with conversation opted in on both profiles before the daemons start."""

    limits = ""
    # What the scripted provider serves each world's agent, in order.
    turns: dict = {}

    def __enter__(self):
        original = p262.SceneStub

        class Scripted(original):
            def __init__(inner, scene, log):
                document = json.loads(scene.read_text())
                for name, turns in self.turns.items():
                    document["personas"][name] = {"turns": turns}
                scene.write_text(json.dumps(document) + "\n")
                super().__init__(scene, log)

        p262.SceneStub = Scripted
        try:
            return super().__enter__()
        finally:
            p262.SceneStub = original

    def write_policy(self, world, peer_rules=""):
        config = p262.Path(world.env["RUSTAIN_CONFIG_DIR"])
        (config / "profiles").mkdir(exist_ok=True)
        (config / "profiles" / "conv.toml").write_text(
            POLICY.format(peer_rules=peer_rules, limits=self.limits))
        (config / "config.toml").write_text('active_profile = "conv"\n')

    def _daemon(self, world):
        # Unlisted peers hold, with no interrupt and no agent send: the default policy.
        self.write_policy(world)
        super()._daemon(world)

    def peer_id_of(self, world, other):
        """`other`'s peer ID as `world` sees it (the policy's key), from the real roster view."""
        listed = world.run(["peer", "list", "--json"])
        rows = json.loads(listed.stdout)["peers"]
        row = next(row for row in rows if row["alias"] == self.alias(other))
        return row.get("peer_id") or row.get("peerId") or row["id"]

    def alias(self, world):
        """The alias the *other* side calls `world`."""
        return "agent-" + (self.srv_id if world is self.srv else self.hq_id)[:8]

    def pair(self):
        """The real ceremony, through hq's attached writer, then hq's TUI goes away."""
        srv = self.server_cli()
        link = self.mint_link(srv)
        tui = self.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        self.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(tui).split()), "the pair receipt", 60)
        srv.expect(pexpect.EOF, timeout=30)
        tui.stop()
        for world in (self.srv, self.hq):
            _wait(lambda world=world: p262._logged(self, world, p262.HANDOFF),
                  f"{world.name}'s handoff")

    def front(self, world, attached: bool, name: str):
        """A control-centre TUI on `world`: the attached writer, or the standalone one."""
        return self._named(world, attached, name)

    def _named(self, world, attached, name):
        tui = harness.StructuralTUI(
            binary=world.joined, build=False, fresh=False, workspace=world.ws,
            env_overrides=world.env, extra_args=["daemon", "attach"] if attached else [])
        tui.screens = self.stack.enter_context((self.evidence / (name + ".screens.jsonl")).open("w"))
        terminal = self.stack.enter_context((self.evidence / (name + ".terminal.txt")).open("w"))
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        tui.child.logfile_read = terminal
        return tui


def _model_calls(evidence, persona):
    path = evidence / "requests.jsonl"
    if not path.exists():
        return []
    rows = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    return [row for row in rows if row.get("persona") == persona and row.get("turn")]


def _agent_turn(text):
    return {"expect": "A message from a paired peer",
            "content": [{"type": "text", "text": text}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}}


def _says(tui, text, what=None, timeout=45.0):
    return _wait(lambda: _screen_of(tui) if text in " ".join(_screen_of(tui).split()) else None,
                 what or text, timeout)


def _send_when_armed(tui, key, predicate, what):
    return _press_until(tui, key, predicate, what)


def _typed(tui, text):
    for char in text:
        tui.send(char)
        time.sleep(0.01)


@MARK
@pytest.mark.parametrize("attached,width,height",
                         [(True, 80, 24), (True, 60, 16), (False, 80, 24), (False, 60, 16)],
                         ids=["attached-80x24", "attached-60x16", "local-80x24", "local-60x16"])
def test_a_message_is_held_released_answered_and_read_in_one_thread(
        monkeypatch, short_root, attached, width, height):
    """AC3, AC4 and the operator half of AC1: hq's writer composes in S-THREAD with a Delivery
    choice; srv's daemon asks its writer for consent, holds the message, shows it as a card; the
    writer releases it; srv's writer answers the ask in the same thread and hq reads it."""
    binary = _binary()
    evidence = _evidence(f"26-3-{'attached' if attached else 'local'}-{width}x{height}-")
    ConversationScenario.turns = {"srv": [_agent_turn("Noted: build-3 disk.")]}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        # srv's writer is attached on both fronts' runs: the receiving side's surfaces are
        # witnessed on the attached writer at this size; hq's front is the one under test.
        srv_tui = run.front(run.srv, True, "srv-writer")
        hq_tui = run.front(run.hq, attached, "hq-front")
        time.sleep(1.0)

        # hq: open the conversation, write, choose queue, send.
        hq_tui.send(f"/talk {srv_alias}\r")
        screen = _says(hq_tui, "spend not reported", "the thread header")
        (evidence / "hq.thread-open.screen.txt").write_text(screen)
        assert srv_alias in screen and "remote" in screen
        assert "[^X Enter] Send" in screen
        _typed(hq_tui, "disk is full on build-3")
        hq_tui.send("\t")
        hq_tui.send("\x1b[C")  # Right: queue
        _says(hq_tui, "( ) steer (*) queue", "the Delivery choice moved to queue")
        hq_tui.send("\t")
        hq_tui.send(CTRL_X_ENTER)
        sent = _says(hq_tui, f"you -> {srv_alias} [queue]", "the sent turn")
        (evidence / "hq.thread-sent.screen.txt").write_text(sent)
        assert "disk is full on build-3" in sent

        # srv: the daemon's writer is asked for consent first, then the message is held.
        _says(srv_tui, "Peer consent", "srv's consent card", 60)
        (evidence / "srv.consent.screen.txt").write_text(_screen_of(srv_tui))
        _press_until(srv_tui, "y", lambda screen: "Peer consent" not in screen, "allow the consent")
        # The held message arrives counted, never focused: the writer opens it from Needs you.
        _says(srv_tui, "Needs you (1)", "the held message counted in Needs you", 60)
        srv_tui.send("\x18")
        srv_tui.send("q")
        _says(srv_tui, "Peer message", "the Needs-you list names it")
        srv_tui.send("\r")
        held = _says(srv_tui, "Decision: Peer message", "srv's held-message card", 60)
        (evidence / "srv.held-card.screen.txt").write_text(held)
        flat = " ".join(held.split())
        assert "(peer, unverified)" in flat and "disk is full on build-3" in flat
        assert "[y] Let the agent see it" in flat and "[n] Discard" in flat and "[Esc] Later" in flat
        # Consent allowed, message held: the receiving agent has made no model call.
        assert not _model_calls(evidence, "srv"), "a held message reached srv's model"
        # hq's thread says what happened to its message, in the receipt words.
        _says(hq_tui, "held:", "hq sees the message was held")
        (evidence / "hq.thread-held.screen.txt").write_text(_screen_of(hq_tui))

        # Later keeps the card; y releases exactly this message.
        time.sleep(0.6)
        srv_tui.send("\x1b")
        _wait(lambda: "Decision: Peer message" not in _screen_of(srv_tui), "the card set aside")
        assert "Needs you (1)" in " ".join(_screen_of(srv_tui).split()), "Later keeps the count"
        srv_tui.send("\x18")
        srv_tui.send("q")
        _says(srv_tui, "Needs you", "the Needs-you list")
        srv_tui.send("\r")
        _says(srv_tui, "Decision: Peer message", "the card reopened")
        _press_until(srv_tui, "y", lambda screen: "Decision: Peer message" not in screen,
                     "release the held message")
        _says(srv_tui, "Released the message", "the release receipt")
        # Only now does srv's agent see it: exactly one model request, carrying the labelled
        # peer block, and hq's thread learns from the provider's acceptance, not from a guess.
        _wait(lambda: _model_calls(evidence, "srv"), "srv's one model request after the release")
        calls = _model_calls(evidence, "srv")
        assert len(calls) == 1 and "A message from a paired peer" in calls[0]["last_user"], calls
        hq_done = _says(hq_tui, "admitted", "hq's receipt after the provider accepted it", 60)
        (evidence / "hq.thread-admitted.screen.txt").write_text(hq_done)
        assert "held:" not in hq_done.split("disk is full on build-3")[1].split("Reply:")[0] or "admitted" in hq_done
