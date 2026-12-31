"""Story 26.7 AC6: the by-hand journey needs no manual configuration edit.

The shipped binary again: `rustain relay pair-local`, two fresh workspaces with a daemon each and
**no policy of any kind** (an empty `config.toml`, no profile), `rustain pair --talk` on srv in a
PTY, `/pair talk` and the pasted link at hq's attached writer, then a real message across the
relay. Nothing in either configuration directory is written by the test or by a person: the only
change is the file rustain writes itself when each operator confirms the words.

Negative cases through the same front doors: without the opt-in the message is refused as it
always was; a rule the operator wrote by hand for the peer wins over the opt-in and is left byte
for byte as written; `peer revoke` takes the opt-in out again.

A one-host witness (see the 26.2 and 26.3 witnesses): it is not the two-machine run (26.9).
"""
from __future__ import annotations

import hashlib
import json
import stat
import time
from pathlib import Path

import pexpect
import pytest

from test_story_26_2_pairing import (  # noqa: F401  (fixtures and helpers of the 26.2 witness)
    MARK, PRESS, Scenario, _binary, _evidence, _press_until, _screen_of, _srv_press_until, _wait,
    short_root,
)
from test_story_26_3_conversation import (
    ConversationScenario, _agent_turn, _cli_send, _model_calls, _open_held_card, _says,
    peer_id_of_endpoint,
)

OPT_IN_FILE = "conversation-opt-in.toml"


def _config(world) -> Path:
    return Path(world.env["RUSTAIN_CONFIG_DIR"])


def _runtime_state(name: str) -> bool:
    """Files the daemon and the pairing keep in that directory while they run (its lock and pid,
    the consent it was asked for, a room's journal, the pairing and reach records): state that
    rustain writes by itself, not configuration."""
    return name.startswith(("daemon.", "rooms/", "p2p")) or name == "permissions.toml"


def _snapshot(world) -> dict[str, str]:
    """Every file of the operator's configuration directory that is configuration, by name,
    with its digest."""
    root = _config(world)
    return {name: hashlib.sha256((root / name).read_bytes()).hexdigest()
            for name in sorted(str(path.relative_to(root)) for path in root.rglob("*")
                               if path.is_file())
            if not _runtime_state(name)}


class OptInScenario(ConversationScenario):
    """The 26.2 ceremony with the operators' configuration left exactly as a new install has it:
    no profile and no policy are written before the daemons start."""

    turns: dict = {}

    def _daemon(self, world):
        Scenario._daemon(self, world)

    def server_cli(self, *args):
        log = self.stack.enter_context((self.evidence / "srv.pair.terminal.txt").open("w"))
        child = pexpect.spawn(str(self.srv.joined), ["pair", *args], cwd=str(self.srv.ws),
                              env=self.srv.env, encoding="utf-8", timeout=60,
                              dimensions=(self.height, self.width))
        child.delaybeforesend = 0
        child.logfile_read = log
        self.stack.callback(child.close, force=True)
        return child

    def pair_with(self, srv_args, hq_slash, srv_key="y", hq_key="y", world=None):
        """The ceremony, as two people do it: srv runs `rustain pair <srv_args>`; hq types
        `hq_slash` (when given) and pastes the link; each confirms the words with its key (`y`:
        the words match; `t`: they match and let the agents talk). Returns srv's whole
        terminal and hq's receipt text."""
        already = self._handoffs(self.srv)
        srv = self.server_cli(*srv_args)
        link = self.mint_link(srv)
        world = world or self.hq
        tui = self.hq_tui(attached=True, world=world)
        if hq_slash:
            tui.send(hq_slash + "\r")
            _says(tui, "Conversation: ON", "hq's frame says the opt-in is asked for")
        tui.send(PRESS.format(link))
        self.words_of(tui)
        card = " ".join(_screen_of(tui).replace("│", " ").split())
        assert "press t" in card, f"the words card names the talk key: {card}"
        _press_until(tui, hq_key, lambda screen: "You confirmed. Waiting for" in screen, hq_key)
        _srv_press_until(srv, srv_key, r"round trip \d+ ms", "the server's receipt")
        receipt = _wait(lambda: " ".join(_screen_of(tui).split()) if "Paired with" in
                        " ".join(_screen_of(tui).split()) else None, "the pair receipt", 60)
        srv.expect(pexpect.EOF, timeout=30)
        # The toast carries the receipt's first row; the whole receipt is in the log.
        tui.open_notification_log()
        log = tui.read_notification_detail("Paired with")
        tui.close_notification_log()
        tui.stop()
        _wait(lambda: self._handoffs(self.srv) > already, "srv's handoff")
        _wait(lambda: self._handoffs(world) > 0, f"{world.name}'s handoff")
        return srv.before, log


def _only_added(world, before):
    """What appeared in `world`'s configuration directory since `before`, and that nothing that
    was there changed."""
    after = _snapshot(world)
    changed = {name for name in before if after.get(name) != before[name]}
    assert not changed, f"{world.name}: files changed: {changed}"
    return sorted(set(after) - set(before))


def _block_of(world, peer_endpoint):
    text = (_config(world) / OPT_IN_FILE).read_text()
    peer = peer_id_of_endpoint(peer_endpoint)
    assert f'[peers."{peer}"]' in text, text
    return text


@MARK
@pytest.mark.timeout(420)
@pytest.mark.parametrize("mode", ["keys", "flags"])
def test_the_by_hand_journey_runs_with_no_file_edited_and_revoke_takes_the_opt_in_out(
        monkeypatch, short_root, mode):
    """`keys`: the opt-in is the confirming key `t` instead of `y` on each words card, so the
    journey takes exactly the acts it takes without an opt-in. `flags`: `rustain pair --talk` and
    `/pair talk` (one more typed act on hq)."""
    binary = _binary()
    evidence = _evidence("26-7-opt-in-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted: build-3 disk.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        before = {world.name: _snapshot(world) for world in (run.srv, run.hq)}
        for world in (run.srv, run.hq):
            # What a new install has: an empty config.toml (srv also names its relay, which is
            # setting up the relay, not a policy). No profile and no policy of any kind.
            assert set(before[world.name]) <= {"config.toml", "relay.json"}, before[world.name]
            assert before[world.name]["config.toml"] == hashlib.sha256(b"").hexdigest()
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)

        if mode == "keys":
            srv_terminal, hq_receipt = run.pair_with([], None, srv_key="t", hq_key="t")
        else:
            srv_terminal, hq_receipt = run.pair_with(["--talk"], "/pair talk")
        (evidence / "hq.receipt.txt").write_text(hq_receipt)
        flat_srv = " ".join(srv_terminal.split())
        assert f"Conversation with {hq_alias}: on, as you asked." in flat_srv, flat_srv
        assert f"Conversation with {srv_alias}: on, as you asked." in hq_receipt, hq_receipt

        # The only thing that changed in either directory is the file rustain wrote itself.
        for world, other in ((run.srv, run.hq_id), (run.hq, run.srv_id)):
            assert _only_added(world, before[world.name]) == [OPT_IN_FILE]
            written = _config(world) / OPT_IN_FILE
            assert stat.S_IMODE(written.stat().st_mode) == 0o600
            text = _block_of(world, other)
            assert 'accept = "allow"' in text and "agent_sends = true" in text
            assert "can_interrupt" not in text, "an opt-in never grants the interrupt"

        # And it works, with no restart: hq sends, srv's writer grants the sender once, srv's
        # agent is woken by it.
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq, srv_alias, "disk is full on build-3", "--mode", "steer", wait="3")
        (evidence / "hq.send.txt").write_text(sent.stdout + sent.stderr)
        _says(srv_tui, "Decision: Peer consent", "srv's sender-consent card", 60)
        _press_until(srv_tui, "a", lambda screen: "Decision: Peer consent" not in screen,
                     "always allow the sender's key")
        _wait(lambda: len(_model_calls(evidence, "srv")) == 1, "srv's agent woken by hq", 60)
        calls = _model_calls(evidence, "srv")
        assert "A message from a paired peer" in calls[0]["last_user"], calls
        for world in (run.srv, run.hq):
            assert _only_added(world, before[world.name]) == [OPT_IN_FILE]

        # Revoke removes what the opt-in added, and only that.
        revoked = run.srv.run(["peer", "revoke", hq_alias])
        (evidence / "srv.revoke.txt").write_text(revoked.stdout + revoked.stderr)
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        assert "Removed: the conversation opt-in made at pairing." in revoked.stdout
        assert _snapshot(run.srv) == before["srv"], "srv's configuration is as it was found"
        assert OPT_IN_FILE in _snapshot(run.hq), "hq's own opt-in is its own to revoke"
        revoked_hq = run.hq.run(["peer", "revoke", srv_alias])
        assert "Removed: the conversation opt-in made at pairing." in revoked_hq.stdout
        assert _snapshot(run.hq) == before["hq"]


@MARK
@pytest.mark.timeout(420)
def test_without_the_opt_in_the_message_is_refused_as_before_and_no_file_appears(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-7-no-opt-in-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        before = {world.name: _snapshot(world) for world in (run.srv, run.hq)}
        srv_alias = run.alias(run.srv)
        srv_terminal, hq_receipt = run.pair_with([], None)
        assert "Conversation with" not in " ".join(srv_terminal.split()), srv_terminal
        assert "Conversation with" not in hq_receipt, hq_receipt
        for world in (run.srv, run.hq):
            assert _snapshot(world) == before[world.name], "pairing alone writes no policy"
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq, srv_alias, "hello", "--mode", "steer", wait="5")
        output = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(output)
        assert sent.returncode != 0 or "refused" in output.lower() or "off" in output.lower(), output
        time.sleep(3)
        assert not _model_calls(evidence, "srv"), "srv's agent was woken without an opt-in"
        assert "Decision:" not in _screen_of(srv_tui), "nothing reached srv's writer either"


@MARK
@pytest.mark.timeout(420)
def test_a_rule_written_by_hand_for_the_peer_wins_over_the_opt_in_and_is_left_as_written(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-7-hand-written-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv_alias = run.alias(run.srv)
        # The one thing the operator wrote before pairing: srv holds whatever hq sends.
        config = _config(run.srv)
        (config / "profiles").mkdir(exist_ok=True)
        profile = (
            'name = "mine"\nextends = "coding"\n\n[tools]\nadapter = "composite"\n\n'
            f'[tools.config.conversation.peers."{peer_id_of_endpoint(run.hq_id)}"]\n'
            'accept = "hold"\n')
        (config / "profiles" / "mine.toml").write_text(profile)
        (config / "config.toml").write_text('active_profile = "mine"\n')
        # The daemons started before this file existed; restart srv's so it carries the profile.
        import os
        import signal
        os.killpg(run.srv.daemon.pid, signal.SIGTERM)
        run.srv.daemon.wait(timeout=30)
        run._daemon(run.srv)
        before = _snapshot(run.srv)

        srv_terminal, _ = run.pair_with(["--talk"], "/pair talk")
        assert "Conversation with" in " ".join(srv_terminal.split())
        after = _snapshot(run.srv)
        assert {name for name in before if after[name] != before[name]} == set(), \
            "the hand-written profile and config.toml are byte for byte as written"
        assert set(after) - set(before) == {OPT_IN_FILE}
        assert (config / "profiles" / "mine.toml").read_text() == profile

        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq, srv_alias, "please look", "--mode", "steer", wait="3")
        (evidence / "hq.send.txt").write_text(sent.stdout + sent.stderr)
        _says(srv_tui, "Decision: Peer consent", "srv's sender-consent card", 60)
        _press_until(srv_tui, "a", lambda screen: "Decision: Peer consent" not in screen,
                     "always allow the sender's key")
        card = _open_held_card(srv_tui, "the message the profile holds")
        assert "please look" in " ".join(card.split())
        assert not _model_calls(evidence, "srv"), \
            "the profile's hold stands: the opt-in did not let the message through"


@MARK
@pytest.mark.timeout(600)
def test_an_opt_in_saved_on_a_daemon_that_cannot_act_on_it_says_so_and_acts_after_one_restart(
        monkeypatch, short_root):
    """srv pairs once without conversation (its transport comes up without it), then pairs a
    second control centre with `t`: the file is written, the receipt says a restart is needed,
    and after that one restart hq2's message is received."""
    binary = _binary()
    evidence = _evidence("26-7-restart-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with([], None)  # plain y on both: conversation stays off
        assert OPT_IN_FILE not in _snapshot(run.srv)
        run._daemon(run.hq2)
        srv_terminal, hq2_receipt = run.pair_with([], None, srv_key="t", hq_key="t", world=run.hq2)
        flat = " ".join(srv_terminal.split())
        assert "saved, but NOT yet on" in flat and "rustain daemon stop" in flat, flat
        assert "on, as you asked" in hq2_receipt, "hq2's first pairing composes it at once"
        assert OPT_IN_FILE in _snapshot(run.srv), "saved all the same"

        run.kill(run.srv)
        run.restart(run.srv)
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq2, "agent-" + run.srv_id[:8], "after the restart", "--mode", "steer",
                         wait="3")
        (evidence / "hq2.send.txt").write_text(sent.stdout + sent.stderr)
        _says(srv_tui, "Decision: Peer consent", "srv's sender-consent card", 60)
        _press_until(srv_tui, "a", lambda screen: "Decision: Peer consent" not in screen,
                     "always allow the sender's key")
        _wait(lambda: len(_model_calls(evidence, "srv")) == 1, "srv's agent woken by hq2", 60)
