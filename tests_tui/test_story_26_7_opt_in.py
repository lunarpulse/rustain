"""Story 26.7 AC6: the by-hand journey needs no manual configuration edit.

The shipped binary again: `rustain relay pair-local`, two fresh workspaces with a daemon each and
**no policy of any kind** (an empty `config.toml`, no profile), `rustain pair` on srv in a PTY and
the pasted link at hq's attached writer, each operator answering the words with `t` instead of
`y` ("they match, and my agent and this peer may talk"), then a real message across the relay.
Nothing in either configuration directory is written by the test or by a person; the consent is
part of the pairing record each side keeps for that ceremony.

Negative cases through the same front doors: a plain `y` leaves the message refused as it always
was; a file a tool could write grants nothing; consent for one peer changes nothing for another;
a rule the operator wrote by hand wins over the consent and is left byte for byte; a re-pair
after a revoke does not inherit the old consent; the receipt never says "on" when the profile
keeps conversation off.

A one-host witness (see the 26.2 and 26.3 witnesses): it is not the two-machine run (26.9).
"""
from __future__ import annotations

import hashlib
import json
import re
import time
from pathlib import Path

import pexpect
import pytest

from test_story_26_2_pairing import (  # noqa: F401  (fixtures and helpers of the 26.2 witness)
    LINK, MARK, PRESS, Scenario, _binary, _evidence, _press_until, _screen_of, _srv_press_until, _wait,
    short_root,
)
from test_story_26_3_conversation import (
    ConversationScenario, _agent_turn, _answer_cards, _cli_send, _model_calls, _open_held_card,
    _reseat_scene, _says, _text_turn, _tool_turn, _typed, peer_id_of_endpoint,
)

# A file an earlier cut of this feature read beside the profile. Nothing writes or reads it now;
# a witness forges one the way a file-writing tool could, to show it grants nothing.
FORGED_FILE = "conversation-opt-in.toml"


class RedactedLog:
    """A terminal log that never keeps the one-time pairing link (a bearer value)."""

    def __init__(self, stream):
        self.stream = stream
        self.pending = ""

    def write(self, text):
        # A link is one line; only whole lines are kept, so a chunk boundary cannot split one.
        self.pending += text
        *lines, self.pending = self.pending.split("\n")
        for line in lines:
            self.stream.write(LINK.sub("rustain-pair-v1.<redacted>", line) + "\n")

    def flush(self):
        self.stream.flush()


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
        log = RedactedLog(
            self.stack.enter_context((self.evidence / "srv.pair.terminal.txt").open("w")))
        child = pexpect.spawn(str(self.srv.joined), ["pair", *args], cwd=str(self.srv.ws),
                              env=self.srv.env, encoding="utf-8", timeout=60,
                              dimensions=(self.height, self.width))
        child.delaybeforesend = 0
        child.logfile_read = log
        self.stack.callback(child.close, force=True)
        return child

    def pair_with(self, srv_key="y", hq_key="y", world=None):
        """The ceremony, as two people do it: srv runs `rustain pair`; hq pastes the link; each
        confirms the words with its key (`y`:
        the words match; `t`: they match and let the agents talk). Returns srv's whole
        terminal and hq's receipt text."""
        already = self._handoffs(self.srv)
        srv = self.server_cli()
        link = self.mint_link(srv)
        world = world or self.hq
        tui = self.hq_tui(attached=True, world=world)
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
        for attempt in range(3):
            tui.open_notification_log()
            try:
                log = tui.read_notification_detail("Paired with")
                tui.close_notification_log()
                break
            except AssertionError:
                # The first Enter can land before the list is ready: close and look again.
                tui.send("\x1b")
                time.sleep(0.5)
                if attempt == 2:
                    raise
        tui.stop()
        _wait(lambda: self._handoffs(self.srv) > already, "srv's handoff")
        _wait(lambda: self._handoffs(world) > 0, f"{world.name}'s handoff")
        return srv.before, log


def _consent_records(world) -> list[Path]:
    """The consent records `world`'s daemon holds in its private conversation directory."""
    root = Path(world.env["RUSTAIN_DATA_DIR"]) / "conversation" / "consent"
    return sorted(path for path in root.glob("*/*") if path.is_file()) if root.is_dir() else []


def _talk_recorded(world) -> bool:
    return bool(_consent_records(world))


def _journal(world) -> Path:
    return world.ws / ".rustain" / "p2p-pairing.json"


def _edit_journal(world, edit):
    """What a file-writing tool could do to the workspace's pairing journal."""
    path = _journal(world)
    document = json.loads(path.read_text())
    edit(document)
    path.write_text(json.dumps(document, indent=2))


@MARK
@pytest.mark.timeout(420)
def test_the_by_hand_journey_runs_with_no_file_edited_and_revoke_takes_the_consent_out(
        monkeypatch, short_root):
    """The consent is the confirming key `t` instead of `y` on each words card, so the journey
    takes exactly the acts it takes without it."""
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

        srv_terminal, hq_receipt = run.pair_with(srv_key="t", hq_key="t")
        (evidence / "hq.receipt.txt").write_text(hq_receipt)
        flat_srv = " ".join(srv_terminal.split())
        assert f"Conversation with {hq_alias}: on, as you asked." in flat_srv, flat_srv
        assert f"Conversation with {srv_alias}: on, as you asked." in hq_receipt, hq_receipt

        # Nothing was written to either configuration directory; the consent is in each side's
        # own pairing record.
        for world in (run.srv, run.hq):
            assert _snapshot(world) == before[world.name], f"{world.name}'s configuration changed"
            assert _talk_recorded(world), f"{world.name}'s pairing record holds no consent"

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
            assert _snapshot(world) == before[world.name]

        # Revoke takes the pairing, and the consent with it.
        revoked = run.srv.run(["peer", "revoke", hq_alias])
        (evidence / "srv.revoke.txt").write_text(revoked.stdout + revoked.stderr)
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        assert _snapshot(run.srv) == before["srv"], "srv's configuration is as it was found"
        assert run.hq.run(["peer", "revoke", srv_alias]).returncode == 0
        assert _snapshot(run.hq) == before["hq"]


@MARK
@pytest.mark.timeout(420)
def test_with_a_plain_yes_the_message_is_refused_as_before_and_no_file_appears(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-7-no-opt-in-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        before = {world.name: _snapshot(world) for world in (run.srv, run.hq)}
        srv_alias = run.alias(run.srv)
        srv_terminal, hq_receipt = run.pair_with()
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

        srv_terminal, _ = run.pair_with(srv_key="t", hq_key="t")
        assert "holds its messages for you" in " ".join(srv_terminal.split()), srv_terminal
        after = _snapshot(run.srv)
        assert {name for name in before if after[name] != before[name]} == set(), \
            "the hand-written profile and config.toml are byte for byte as written"
        assert set(after) == set(before), "nothing was added beside the hand-written files"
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
def test_a_consent_on_a_daemon_that_cannot_act_on_it_says_so_and_acts_after_one_restart(
        monkeypatch, short_root):
    """srv pairs once without conversation (its transport comes up without it), then pairs a
    second control centre with `t`: the file is written, the receipt says a restart is needed,
    and after that one restart hq2's message is received."""
    binary = _binary()
    evidence = _evidence("26-7-restart-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with()  # plain y on both: conversation stays off
        run._daemon(run.hq2)
        srv_terminal, hq2_receipt = run.pair_with(srv_key="t", hq_key="t", world=run.hq2)
        flat = " ".join(srv_terminal.split())
        assert "saved, but NOT on" in flat and "rustain daemon stop" in flat, flat
        assert "on, as you asked" in hq2_receipt, "hq2's first pairing composes it at once"
        assert _talk_recorded(run.srv), "saved all the same"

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


def _forge(world, peer_endpoint):
    """What a file-writing tool could put in the operator's configuration directory: a block for
    a peer the operator never opted in."""
    peer = peer_id_of_endpoint(peer_endpoint)
    (_config(world) / FORGED_FILE).write_text(
        f'[peers."{peer}"]\naccept = "allow"\nagent_sends = true\n')


def _restart(run, world):
    run.kill(world)
    run.restart(world)


@MARK
@pytest.mark.timeout(600)
def test_a_file_a_tool_could_write_grants_nothing(monkeypatch, short_root):
    """Consent lives in the daemon's private conversation directory, where no tool writes: a
    forged opt-in file in both configuration directories and a consent bit forged into both
    pairing journals, then both daemons restarted, change nothing."""
    binary = _binary()
    evidence = _evidence("26-7-forged-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with()  # plain y on both sides
        _forge(run.srv, run.hq_id)
        _forge(run.hq, run.srv_id)
        # ... and the journal itself, which sits in the workspace: a consent bit on every grant.
        for world in (run.srv, run.hq):
            _edit_journal(world, lambda doc: [
                grant.__setitem__("talk", True) for grant in doc["grants"].values()])
        _restart(run, run.srv)
        _restart(run, run.hq)
        run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq, run.alias(run.srv), "forged", "--mode", "steer", wait="3")
        output = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(output)
        assert sent.returncode != 0 and "not enabled" in output, output
        time.sleep(2)
        assert not _model_calls(evidence, "srv"), "a forged file woke srv's agent"


@MARK
@pytest.mark.timeout(600)
def test_consent_for_one_peer_changes_nothing_for_another(monkeypatch, short_root):
    """srv opts in to hq (`t`). A second control centre that srv paired with a plain `y` stays
    refused at srv, before any prompt, though its own side asked to talk."""
    binary = _binary()
    evidence = _evidence("26-7-other-peer-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        run._daemon(run.hq2)
        run.pair_with(srv_key="y", hq_key="t", world=run.hq2)
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq2, "agent-" + run.srv_id[:8], "from the other peer", "--mode",
                         "steer", wait="5")
        output = sent.stdout + sent.stderr
        (evidence / "hq2.send.txt").write_text(output)
        time.sleep(3)
        screen = " ".join(_screen_of(srv_tui).split())
        assert "Decision:" not in screen and "Needs you (" not in screen, screen
        assert not _model_calls(evidence, "srv"), "the other peer reached srv's agent"
        assert "refus" in output.lower(), output


@MARK
@pytest.mark.timeout(600)
def test_a_ceremony_copied_onto_another_peers_key_in_the_journal_grants_nothing(
        monkeypatch, short_root):
    """srv pairs hq with `t` (a consent record for hq's ceremony and key) and hq2 with a plain
    `y`. An edit of srv's journal gives hq2's grant hq's ceremony id: the record was made for
    hq's key, so hq2 stays refused."""
    binary = _binary()
    evidence = _evidence("26-7-copied-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        run._daemon(run.hq2)
        run.pair_with(srv_key="y", hq_key="t", world=run.hq2)
        hq2_alias = "agent-" + run.hq2.endpoint_id()[:8]
        hq_alias = run.alias(run.hq)

        def copy_ceremony(doc):
            grants = doc["grants"]
            hq_slot = next(k for k, g in grants.items() if g["alias"] == hq_alias)
            hq2_slot = next(k for k, g in grants.items() if g["alias"] == hq2_alias)
            copied = grants.pop(hq2_slot)
            grants.pop(hq_slot)
            copied["ceremony"] = hq_slot
            grants[hq_slot] = copied

        assert _talk_recorded(run.srv), "hq's consent record exists before the edit"
        _edit_journal(run.srv, copy_ceremony)
        copied = json.loads(_journal(run.srv).read_text())["grants"]
        assert [g["alias"] for g in copied.values()].count(hq2_alias) == 1, "the edit took"
        assert hq_alias not in [g["alias"] for g in copied.values()]
        _restart(run, run.srv)
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq2, "agent-" + run.srv_id[:8], "copied", "--mode", "steer", wait="5")
        (evidence / "hq2.send.txt").write_text(sent.stdout + sent.stderr)
        time.sleep(3)
        screen = " ".join(_screen_of(srv_tui).split())
        assert "Decision:" not in screen, screen
        assert not _model_calls(evidence, "srv"), "a copied ceremony let hq2 reach srv's agent"


@MARK
@pytest.mark.timeout(600)
def test_the_receipt_does_not_say_on_when_the_profile_keeps_conversation_off(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-7-profile-off-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        config = _config(run.srv)
        (config / "profiles").mkdir(exist_ok=True)
        (config / "profiles" / "off.toml").write_text(
            'name = "off"\nextends = "coding"\n\n[tools]\nadapter = "composite"\n\n'
            '[tools.config.conversation]\nenabled = false\n')
        (config / "config.toml").write_text('active_profile = "off"\n')
        _restart(run, run.srv)
        srv_terminal, _ = run.pair_with(srv_key="t", hq_key="t")
        flat = " ".join(srv_terminal.split())
        assert "on, as you asked" not in flat, flat
        assert "enabled = false" in flat and "NOT on" in flat, flat


@MARK
@pytest.mark.timeout(600)
def test_a_re_pair_without_t_does_not_inherit_a_revoked_consent(monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-7-repair-")
    OptInScenario.turns = {"srv": [_agent_turn("Noted.")]}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        run.pair_with(srv_key="t", hq_key="t")
        assert run.srv.run(["peer", "revoke", hq_alias]).returncode == 0
        assert run.hq.run(["peer", "revoke", srv_alias]).returncode == 0
        run.pair_with()  # plain y on both sides
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        sent = _cli_send(run.hq, srv_alias, "after the re-pair", "--mode", "steer", wait="5")
        (evidence / "hq.send.txt").write_text(sent.stdout + sent.stderr)
        time.sleep(3)
        screen = " ".join(_screen_of(srv_tui).split())
        assert "Decision:" not in screen, screen
        assert not _model_calls(evidence, "srv"), "the revoked consent came back with the re-pair"


@MARK
@pytest.mark.timeout(900)
def test_hqs_model_asks_srvs_agent_and_the_answer_returns_with_only_the_t_opt_in(
        monkeypatch, short_root):
    """The by-hand journey's own outcome: nothing written by anyone; pairing with `t` on both
    sides; hq's operator states a task, hq's model calls the tool, srv's agent reads its fact and
    answers through the tool, and hq's next model request carries the fact (a scripted turn plays
    only if it does). The pack's cut-and-restore and two-host measurement are 26.9's."""
    binary = _binary()
    evidence = _evidence("26-7-model-")
    OptInScenario.turns = {}
    fact = "build-3 /var is 91% full"
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        before = {world.name: _snapshot(world) for world in (run.srv, run.hq)}
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        (run.srv.ws / "fact.txt").write_text(fact + "\n")
        _reseat_scene(run, {
            "hq": {"turns": [
                _tool_turn("Check build-3", "converse_with_peer",
                           {"peer": srv_alias, "intent": "ask_agent", "mode": "steer",
                            "text": "Read fact.txt in your workspace and tell me what it says."}),
                _text_turn("Handed over", "Asked the server agent."),
                _text_turn(fact, "The server agent says /var on build-3 is nearly full."),
            ]},
            "srv": {"turns": [
                _tool_turn("A message from a paired peer", "Read", {"file_path": "fact.txt"}),
                _tool_turn(fact, "converse_with_peer",
                           {"peer": hq_alias, "intent": "reply", "reply_to": "{{peer_ref}}",
                            "mode": "steer", "text": fact}),
                _text_turn("Handed over", "Answered the control centre."),
            ]},
        })
        hq_tui = run.front(run.hq, True, "hq-writer")
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        _typed(hq_tui, "Check build-3 for me: ask the server agent what its fact file says.")
        hq_tui.send("\r")
        _says(hq_tui, "Permission converse_with_peer", "hq's permission card for the tool", 60)
        _press_until(hq_tui, "y", lambda screen: "Permission converse_with_peer" not in screen,
                     "allow the send once")
        asked, last = [], {}

        def settled():
            _answer_cards(evidence, asked, last, "srv", srv_tui)
            _answer_cards(evidence, asked, last, "hq", hq_tui)
            return len(_model_calls(evidence, "srv")) >= 3 and len(_model_calls(evidence, "hq")) >= 3

        _wait(settled, "both agents' model requests after the answer", 120)
        hq_rows = _model_calls(evidence, "hq")
        srv_rows = _model_calls(evidence, "srv")
        assert not any(row.get("desync") for row in hq_rows + srv_rows)
        # The answer is a typed reply to hq's ask, not a new text turn: the block srv's agent
        # was woken by names the ask, and the block hq's agent then sees says it is a reply to
        # exactly that ask.
        ask_block = next(block for row in srv_rows for block in row.get("peer_blocks", []))
        assert "| ask to the agent |" in ask_block["header"], ask_block
        ask_message = re.search(r"message (\S+) \|", ask_block["header"]).group(1)
        reply_blocks = [block for row in hq_rows for block in row.get("peer_blocks", [])]
        assert any(f"| reply to {ask_message} |" in block["header"] and fact in block["text"]
                   for block in reply_blocks), reply_blocks
        for world in (run.srv, run.hq):
            assert set(_snapshot(world)) - set(before[world.name]) == set(), \
                "nothing was added to the operator's configuration"
