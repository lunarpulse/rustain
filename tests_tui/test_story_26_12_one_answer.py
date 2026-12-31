"""Story 26.12 (D-172): one answer at pairing lets the two agents talk.

The shipped binary again: `rustain relay pair-local`, two fresh workspaces with a daemon each,
`rustain pair` on srv in a PTY and the pasted link at hq's attached writer. The operator who
answers the pairing words with `t` has said that the agent and this peer may talk, so the first
conversation message of that peer raises no sender-consent card; tool permission cards stay.

Each case goes through the same front doors a person uses: the pairing in the terminals, the
conversation by `rustain peer send` and by the agents' own tool, the cards on the attached
writers, `rustain peer revoke`, `rustain team untrust` and `rustain team status`.

Negative cases keep the card: a plain `y`, a peer that only pinged, a re-pair after a revoke, a
withdrawn `t`, an unreadable or edited consent record, a forged journal. A one-host witness: it
is not the two-machine run (26.9).
"""
from __future__ import annotations

import os
import re
import time

import pytest

from test_story_26_2_pairing import (  # noqa: F401  (fixtures and helpers of the 26.2 witness)
    MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root,
)
from test_story_26_3_conversation import (
    _agent_turn, _cli_send, _model_calls, _open_held_card, _reseat_scene, _says, _send_until_taken,
    _text_turn, _tool_turn, _typed, peer_id_of_endpoint,
)
from test_story_26_7_opt_in import (
    OptInScenario, _config, _consent_records, _edit_journal, _restart,
)

CARD = "Decision: Peer consent"
PROFILE = """name = "mine"
extends = "coding"

[tools]
adapter = "composite"

[tools.config.conversation]
{enabled}
{peers}
"""


def _profile(world, peers=None, enabled=True):
    """What the operator wrote before pairing: conversation on (or silent) and one rule per
    listed peer endpoint (`accept` = what that rule says)."""
    config = _config(world)
    (config / "profiles").mkdir(exist_ok=True)
    rules = "".join(
        f'\n[tools.config.conversation.peers."{peer_id_of_endpoint(endpoint)}"]\naccept = "{accept}"\n'
        for endpoint, accept in (peers or {}).items())
    (config / "profiles" / "mine.toml").write_text(
        PROFILE.format(enabled="enabled = true" if enabled else "", peers=rules))
    (config / "config.toml").write_text('active_profile = "mine"\n')


class Writer:
    """One attached writer, answered as a person would, counting the sender-consent cards it
    was shown (a card counts once, however long it stays)."""

    def __init__(self, tui):
        self.tui, self.cards, self.visible, self.at = tui, 0, False, 0.0

    def tick(self, key=None):
        screen = _screen_of(self.tui)
        shown = CARD in screen
        if shown and not self.visible:
            self.cards += 1
        self.visible = shown
        if not key or time.monotonic() - self.at <= 0.7:
            return
        if shown:
            self.tui.send(key)
            self.at = time.monotonic()
        # A card raised right after another was answered waits in the decision queue instead
        # of opening over the writer: a person opens it (`Ctrl+X q`, then Enter).
        elif "[Enter] Open" in screen:
            self.tui.send("\r")
            self.at = time.monotonic()
        elif re.search(r"Needs you \(\d+\)", screen):
            self.tui.send("\x18q")
            self.at = time.monotonic()


def _send(sender, alias, body, writer, key, evidence, tag, wait="25"):
    """`peer send` until one is taken, answering the receiver's consent card with `key` (or
    only watching for it); the CLI's whole text."""
    text, _ = _send_until_taken(sender, alias, body, evidence, tag, lambda: writer.tick(key),
                                "--mode", "steer", wait=wait)
    _gone(writer)
    return text


def _gone(writer, key=None):
    """Look until the card is off the writer's screen, so the next one counts as a new card."""
    _wait(lambda: (writer.tick(key), not writer.visible)[1], "the card leaving the screen", 30)


def _calls(evidence, persona):
    return len(_model_calls(evidence, persona))


def _attached(tui):
    _wait(lambda: "attached" in _screen_of(tui), "the writer attached to its daemon", 60)


def _front(run, world, name):
    tui = run.front(world, True, name)
    _attached(tui)
    return tui, Writer(tui)


def _taken_with_no_card(run, sender, alias, body, writer, evidence, tag, persona, expected):
    """A message that must reach the receiver's agent with no card, as one ordinary message."""
    before = writer.cards
    text = _send(sender, alias, body, writer, None, evidence, tag, wait="6")
    _wait(lambda: _calls(evidence, persona) >= expected, f"{persona}'s agent woken ({tag})", 90)
    writer.tick()
    assert writer.cards == before and CARD not in _screen_of(writer.tui), \
        f"{tag}: a card was raised"
    return text


def _held_with_no_card(sender, alias, body, writer, evidence, tag, persona, expected):
    """The first message after a daemon (re)start is held for the writer whatever the sender
    consent (the session just started): it must still raise no card, and releasing it is the
    writer's one act."""
    before = writer.cards
    text = _send(sender, alias, body, writer, None, evidence, tag, wait="6")
    assert "refus" not in text.lower(), text
    card = _open_held_card(writer.tui, "the message held for a new session")
    assert body in " ".join(card.split()), card
    _press_until(writer.tui, "y", lambda screen: "Decision: Peer message" not in screen,
                 "release the held message")
    _wait(lambda: _calls(evidence, persona) >= expected, f"{persona}'s agent woken ({tag})", 90)
    writer.tick()
    assert writer.cards == before, f"{tag}: a sender-consent card was raised"


def _declined_card(run, sender, alias, body, writer, evidence, tag, persona, calls):
    """A message that must raise the card; declining it delivers nothing."""
    before = writer.cards
    text = _send(sender, alias, body, writer, "n", evidence, tag)
    assert writer.cards == before + 1, f"{tag}: the card was shown {writer.cards - before} times"
    assert "refus" in text.lower(), text
    assert _calls(evidence, persona) == calls, f"{tag}: a declined message reached the agent"
    return text


def _fresh_turns(count, persona="srv"):
    return {persona: [_agent_turn("Noted.") for _ in range(count)]}


@MARK
@pytest.mark.timeout(900)
def test_t_on_both_sides_lets_the_agents_talk_with_no_consent_card_and_tool_cards_stay(
        monkeypatch, short_root):
    """The by-hand journey's outcome: pair with `t` on both sides, hq's operator states a task,
    hq's model calls the tool, srv's agent reads its fact and answers through the tool, and hq's
    model receives the answer. Neither writer is shown a sender-consent card; hq's send card and
    srv's reply card (and the file read) each appear once and are answered."""
    binary = _binary()
    evidence = _evidence("26-12-journey-")
    OptInScenario.turns = {}
    fact = "build-3 /var is 91% full"
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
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
        _attached(hq_tui)
        _attached(srv_tui)
        _typed(hq_tui, "Check build-3 for me: ask the server agent what its fact file says.")
        hq_tui.send("\r")
        tools: dict = {}
        shown = {"hq": None, "srv": None}
        pressed = {"hq": 0.0, "srv": 0.0}

        def look(name, tui):
            screen = _screen_of(tui)
            assert CARD not in screen, f"{name} raised a sender-consent card:\n{screen}"
            found = re.search(r"Permission (converse_with_peer|Read)\b", screen)
            tool = found.group(1) if found and ("Decision:" in screen or "Needs you" in screen) \
                else None
            if tool and tool != shown[name]:
                tools[(name, tool)] = tools.get((name, tool), 0) + 1
            shown[name] = tool
            now = time.monotonic()
            if tool and now - pressed[name] > 0.7:
                tui.send("y")
                pressed[name] = now
            elif not tool and now - pressed[name] > 0.7:
                # A card behind a streaming turn is opened from the decision queue.
                if "[Enter] Open" in screen:
                    tui.send("\r")
                    pressed[name] = now
                elif "Decision:" not in screen and re.search(r"Needs you \(\d+\)", screen):
                    tui.send("\x18q")
                    pressed[name] = now

        def settled():
            look("srv", srv_tui)
            look("hq", hq_tui)
            return _calls(evidence, "srv") >= 3 and _calls(evidence, "hq") >= 3

        _wait(settled, "both agents' model requests after the answer", 180)
        assert tools[("hq", "converse_with_peer")] == 1, tools
        assert tools[("srv", "converse_with_peer")] == 1, tools
        # A read inside the workspace raised no permission card here: the outcome is that the
        # agent read the file and its fact reached hq (asserted below), with no card to answer.
        assert ("srv", "Read") not in tools, tools
        rows = [row for who in ("srv", "hq") for row in _model_calls(evidence, who)]
        assert not any(row.get("desync") for row in rows)
        reply_blocks = [block for row in _model_calls(evidence, "hq")
                        for block in row.get("peer_blocks", [])]
        assert any(fact in block["text"] and "| reply to " in block["header"]
                   for block in reply_blocks), reply_blocks


@MARK
@pytest.mark.timeout(600)
def test_t_on_one_side_only_skips_the_card_only_on_that_side(monkeypatch, short_root):
    """srv answers `t`, hq answers `y` and hq's profile allows srv: hq's message reaches srv's
    agent with no card; srv's message to hq raises hq's card, and declining it delivers
    nothing."""
    binary = _binary()
    evidence = _evidence("26-12-one-side-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.hq, {run.srv_id: "allow"})
        _restart(run, run.hq)
        run.pair_with(srv_key="t", hq_key="y")
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        hq_tui, hq_writer = _front(run, run.hq, "hq-writer")
        _taken_with_no_card(run, run.hq, srv_alias, "from hq", srv_writer, evidence,
                            "hq.send", "srv", 1)
        _declined_card(run, run.srv, hq_alias, "from srv", hq_writer, evidence, "srv.send",
                       "hq", 0)
        assert srv_writer.cards == 0


@MARK
@pytest.mark.timeout(600)
def test_a_plain_yes_keeps_the_card_on_both_sides_even_when_the_profiles_allow_the_peer(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-plain-yes-")
    OptInScenario.turns = {**_fresh_turns(1), **_fresh_turns(1, "hq")}
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.srv, {run.hq_id: "allow"})
        _profile(run.hq, {run.srv_id: "allow"})
        _restart(run, run.srv)
        _restart(run, run.hq)
        run.pair_with()
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        hq_tui, hq_writer = _front(run, run.hq, "hq-writer")
        text = _send(run.hq, srv_alias, "from hq", srv_writer, "y", evidence, "hq.send")
        assert srv_writer.cards == 1, srv_writer.cards
        _wait(lambda: _calls(evidence, "srv") == 1, "srv's agent woken once the card is allowed", 90)
        _send(run.srv, hq_alias, "from srv", hq_writer, "y", evidence, "srv.send")
        assert hq_writer.cards == 1, hq_writer.cards
        _wait(lambda: _calls(evidence, "hq") == 1, "hq's agent woken once the card is allowed", 90)


@MARK
@pytest.mark.timeout(600)
def test_a_ping_from_a_t_paired_peer_still_raises_its_card_and_declining_delivers_nothing(
        monkeypatch, short_root):
    import subprocess
    binary = _binary()
    evidence = _evidence("26-12-ping-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias = run.alias(run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")

        def ping():
            return subprocess.Popen(
                [str(run.hq.joined), "peer", "ping", srv_alias], cwd=run.hq.ws, env=run.hq.env,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

        first = ping()
        run.stack.callback(lambda: first.kill() if first.poll() is None else None)
        _wait(lambda: (srv_writer.tick("n"), first.poll() is not None)[1],
              "the declined ping ending", 60)
        out, _ = first.communicate(timeout=60)
        (evidence / "hq.ping-declined.txt").write_text(out)
        assert "accepted." not in out, out
        assert srv_writer.cards == 1
        assert _calls(evidence, "srv") == 0


@MARK
@pytest.mark.timeout(900)
def test_the_profile_wins_a_hold_is_held_and_a_refusal_is_refused_despite_the_t(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-profile-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv_alias = run.alias(run.srv)
        _profile(run.srv, {run.hq_id: "hold"}, enabled=False)
        _restart(run, run.srv)
        run.pair_with(srv_key="t", hq_key="t")
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        sent = _cli_send(run.hq, srv_alias, "please look", "--mode", "steer", wait="3")
        (evidence / "hq.send-held.txt").write_text(sent.stdout + sent.stderr)
        card = _open_held_card(srv_tui, "the message the profile holds")
        srv_writer.tick()
        assert "please look" in " ".join(card.split()) and srv_writer.cards == 0
        assert _calls(evidence, "srv") == 0, "the hold stands: the `t` did not let it through"
        # The operator now refuses the peer: the next message is refused, with no card.
        _profile(run.srv, {run.hq_id: "refuse"}, enabled=False)
        srv_tui.stop()
        _restart(run, run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer-2")
        # The transport is back once a content-free probe is answered; then the send is judged.
        _wait(lambda: "reachable" in (lambda r: r.stdout + r.stderr)(
            run.hq.run(["peer", "probe", srv_alias])), "srv reachable again", 90)
        sent = _cli_send(run.hq, srv_alias, "again", "--mode", "steer", wait="8")
        text = sent.stdout + sent.stderr
        (evidence / "hq.send-refused.txt").write_text(text)
        assert "cannot hold a conversation" in text or "refus" in text.lower(), text
        srv_writer.tick()
        assert srv_writer.cards == 0 and _calls(evidence, "srv") == 0


@MARK
@pytest.mark.timeout(1200)
def test_a_revoked_peer_is_refused_on_the_warm_connection_and_a_y_re_pair_inherits_no_t(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-revoke-")
    OptInScenario.turns = _fresh_turns(3)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.srv, {run.hq_id: "allow"})
        _profile(run.hq)  # conversation on; the peer takes the default rule
        _restart(run, run.srv)
        _restart(run, run.hq)
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        # The profile allowing the peer is not what skips the card: the `t` is.
        _taken_with_no_card(run, run.hq, srv_alias, "talk", srv_writer, evidence, "hq.send-1",
                            "srv", 1)
        revoked = run.srv.run(["peer", "revoke", hq_alias])
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        # hq's connection is warm: its next frame is refused at srv, with no card and no agent.
        after = _cli_send(run.hq, srv_alias, "after the revoke", "--mode", "steer", wait="5")
        text = after.stdout + after.stderr
        (evidence / "hq.send-after-revoke.txt").write_text(text)
        assert "admitted" not in text and "delivered" not in text, text
        srv_writer.tick()
        assert srv_writer.cards == 0 and _calls(evidence, "srv") == 1
        assert run.hq.run(["peer", "revoke", srv_alias]).returncode == 0
        run.pair_with()  # a plain y on both sides
        # The earlier `t` grants nothing: the card is back, and declining it delivers nothing.
        _declined_card(run, run.hq, srv_alias, "after the re-pair", srv_writer, evidence,
                       "hq.send-2", "srv", 1)
        text = _send(run.hq, srv_alias, "allowed once", srv_writer, "y", evidence, "hq.send-3")
        _wait(lambda: _calls(evidence, "srv") == 2, "srv's agent woken once the card is allowed", 90)
        assert srv_writer.cards == 2


@MARK
@pytest.mark.timeout(1500)
def test_untrust_withdraws_the_t_status_lists_it_and_the_latest_decision_wins(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-withdraw-")
    OptInScenario.turns = _fresh_turns(4)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        status = run.srv.run(["team", "status"])
        (evidence / "srv.status-before.txt").write_text(status.stdout + status.stderr)
        assert f"{hq_alias}" in status.stdout and "trusted by pairing" in status.stdout, status.stdout
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        _taken_with_no_card(run, run.hq, srv_alias, "talk", srv_writer, evidence, "hq.send-1",
                            "srv", 1)

        # Withdraw: the command says so, and the next message raises the card.
        untrust = run.srv.run(["team", "untrust", hq_alias])
        (evidence / "srv.untrust.txt").write_text(untrust.stdout + untrust.stderr)
        assert untrust.returncode == 0, untrust.stdout + untrust.stderr
        assert "Withdrew the conversation consent" in untrust.stdout, untrust.stdout
        again = run.srv.run(["team", "untrust", hq_alias])
        assert "nothing changed" in again.stdout, again.stdout
        status = run.srv.run(["team", "status"])
        assert "trusted by pairing" not in status.stdout, status.stdout
        _declined_card(run, run.hq, srv_alias, "after the withdrawal", srv_writer, evidence,
                       "hq.send-2", "srv", 1)

        # A restart keeps the withdrawal.
        srv_tui.stop()
        _restart(run, run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer-2")
        _declined_card(run, run.hq, srv_alias, "after the restart", srv_writer, evidence,
                       "hq.send-3", "srv", 1)

        # Latest decision: revoke, then pair again with `t`: no card.
        assert run.srv.run(["peer", "revoke", hq_alias]).returncode == 0
        assert run.hq.run(["peer", "revoke", srv_alias]).returncode == 0
        run.pair_with(srv_key="t", hq_key="t")
        srv_tui.stop()
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer-3")
        _held_with_no_card(run.hq, srv_alias, "later t", srv_writer, evidence,
                           "hq.send-4", "srv", 2)

        # Restart: the `t` of the standing pairing still skips the card.
        srv_tui.stop()
        _restart(run, run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer-4")
        _held_with_no_card(run.hq, srv_alias, "after a restart", srv_writer, evidence,
                           "hq.send-5", "srv", 3)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.skipif(os.geteuid() == 0, reason="a root process reads a mode-000 file")
def test_an_unreadable_or_edited_consent_record_raises_the_card(monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-unreadable-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.srv, {run.hq_id: "allow"})
        _restart(run, run.srv)
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias = run.alias(run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        (record,) = _consent_records(run.srv)
        original = record.read_text()
        try:
            record.chmod(0)
            _declined_card(run, run.hq, srv_alias, "unreadable", srv_writer, evidence,
                           "hq.send-1", "srv", 0)
            record.chmod(0o600)
            record.write_text("{}\n")
            _declined_card(run, run.hq, srv_alias, "edited", srv_writer, evidence,
                           "hq.send-2", "srv", 0)
        finally:
            record.chmod(0o600)
            record.write_text(original)
        # Positive control: the very record, restored, skips the card again.
        _taken_with_no_card(run, run.hq, srv_alias, "restored", srv_writer, evidence,
                            "hq.send-3", "srv", 1)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("with_key", [False, True], ids=["ceremony-only", "ceremony-and-key"])
def test_a_forged_journal_claiming_a_t_changes_nothing(monkeypatch, short_root, with_key):
    """srv pairs hq with `t` and hq2 with a plain `y`; srv's profile allows hq2. An edit of srv's
    journal marks every grant as consenting and gives hq2's grant hq's ceremony, and in the
    second variant hq's endpoint key too: hq2 keeps its own identity and route, and its grant
    names the protected `t` of another peer. hq2 still meets the card, and declining it
    delivers nothing."""
    binary = _binary()
    evidence = _evidence("26-12-forged-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.hq2_id = run.hq2.endpoint_id()
        _profile(run.srv, {run.hq2_id: "allow"})
        _restart(run, run.srv)
        run.pair_with(srv_key="t", hq_key="t")
        run._daemon(run.hq2)
        run.pair_with(srv_key="y", hq_key="t", world=run.hq2)
        hq_alias = run.alias(run.hq)
        hq2_alias = "agent-" + run.hq2_id[:8]

        def forge(doc):
            grants = doc["grants"]
            hq_slot = next(k for k, g in grants.items() if g["alias"] == hq_alias)
            hq2_slot = next(k for k, g in grants.items() if g["alias"] == hq2_alias)
            copied = grants.pop(hq2_slot)
            hq_grant = grants.pop(hq_slot)
            copied["ceremony"] = hq_slot
            if with_key:
                copied["key"] = hq_grant["key"]
            grants[hq_slot] = copied
            for grant in grants.values():
                grant["talk"] = True

        _edit_journal(run.srv, forge)
        _restart(run, run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        _declined_card(run, run.hq2, "agent-" + run.srv_id[:8], "forged", srv_writer, evidence,
                       "hq2.send", "srv", 0)


def _consent_dir(world):
    (record,) = _consent_records(world)
    return record.parent


def _second_ceremony(run, srv_key="t"):
    """A second ceremony between srv and hq, as far as srv's own answer: srv runs `rustain pair`,
    hq pastes the link and sees the words, srv answers `srv_key`. hq has not answered. Returns
    srv's terminal and hq's attached writer."""
    from test_story_26_2_pairing import PRESS
    srv = run.server_cli()
    link = run.mint_link(srv)
    tui = run.hq_tui(attached=True)
    tui.send(PRESS.format(link))
    run.words_of(tui)
    return srv, tui


@MARK
@pytest.mark.timeout(1200)
def test_a_t_ceremony_that_has_not_succeeded_is_no_consent_even_if_the_journal_names_it(
        monkeypatch, short_root):
    """srv has a plain-`y` pairing with hq. A second ceremony with the same key is waiting for hq:
    srv answered `t`, so a candidate record exists. An edit of srv's journal gives the standing
    `y` grant the candidate's ceremony. The candidate is intent, never consent: the card is
    raised."""
    binary = _binary()
    evidence = _evidence("26-12-candidate-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.srv, {run.hq_id: "allow"})
        _profile(run.hq)
        _restart(run, run.srv)
        _restart(run, run.hq)
        run.pair_with()  # a plain y on both sides: a current qualified pairing, no record
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        assert _consent_records(run.srv) == []
        srv, tui = _second_ceremony(run)
        _wait(lambda: (srv.sendline("t"), len(_consent_records(run.srv)) == 1)[1],
              "srv's candidate", 60)
        candidate = _consent_records(run.srv)[0].name

        def attribute(doc):
            grants = doc["grants"]
            current = next(k for k, g in grants.items()
                           if g["alias"] == hq_alias and g["state"] == "Committed")
            copied = grants.pop(current)
            grants.pop(candidate, None)
            copied["ceremony"] = candidate
            grants[candidate] = copied

        _edit_journal(run.srv, attribute)
        _restart(run, run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        assert [r.name for r in _consent_records(run.srv)] == [candidate]
        _declined_card(run, run.hq, srv_alias, "while the replacement waits", srv_writer,
                       evidence, "hq.send", "srv", 0)
        tui.stop()


@MARK
@pytest.mark.timeout(1200)
def test_a_replacement_that_fails_keeps_the_earlier_consent(monkeypatch, short_root):
    """srv and hq are paired with `t`. A second ceremony is made: srv answers `t`, hq declines.
    The candidate goes and the earlier standing record is as it was: hq's next message still
    raises no card."""
    import pexpect
    binary = _binary()
    evidence = _evidence("26-12-failed-replacement-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias = run.alias(run.srv)
        (old,) = _consent_records(run.srv)
        old_name, old_text = old.name, old.read_text()
        srv, tui = _second_ceremony(run)
        _wait(lambda: (srv.sendline("t"), len(_consent_records(run.srv)) == 2)[1],
              "srv's candidate beside the standing record", 60)
        _wait(lambda: (tui.send("n"), srv.isalive() is False)[1], "the ceremony ending", 60)
        _wait(lambda: len(_consent_records(run.srv)) == 1, "the candidate going", 60)
        (kept,) = _consent_records(run.srv)
        assert (kept.name, kept.read_text()) == (old_name, old_text), "the earlier record is as it was"
        tui.stop()
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        _taken_with_no_card(run, run.hq, srv_alias, "still talking", srv_writer, evidence,
                            "hq.send", "srv", 1)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.skipif(os.geteuid() == 0, reason="a root process reads a mode-000 directory")
def test_an_unreadable_consent_directory_asks_and_grants_nothing_a_dormant_rule_listed(
        monkeypatch, short_root):
    """The common consent directory cannot be read. A `y` peer that has no record and that a
    dormant profile rule would allow is neither refused unseen nor let through: its message
    waits on the card, and allowing the card only holds it for the writer (no `accept = allow`
    from a rule the state woke)."""
    binary = _binary()
    evidence = _evidence("26-12-ancestor-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.hq2_id = run.hq2.endpoint_id()
        # `enabled` unwritten: the listed rule for hq2 is dormant.
        _profile(run.srv, {run.hq2_id: "allow"}, enabled=False)
        _restart(run, run.srv)
        run.pair_with(srv_key="t", hq_key="t")
        run._daemon(run.hq2)
        run.pair_with(srv_key="y", hq_key="t", world=run.hq2)
        srv_alias = "agent-" + run.srv_id[:8]
        root = _consent_records(run.srv)[0].parent.parent
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        root.chmod(0o000)
        try:
            text = _send(run.hq2, srv_alias, "from the y peer", srv_writer, "y", evidence,
                         "hq2.send")
            assert srv_writer.cards == 1, srv_writer.cards
            assert "refus" not in text.lower(), text
            card = _open_held_card(srv_tui, "the message the card only let in")
            assert "from the y peer" in " ".join(card.split())
            assert _calls(evidence, "srv") == 0, "a woken dormant rule ran the message"
        finally:
            root.chmod(0o700)


@MARK
@pytest.mark.timeout(1200)
@pytest.mark.skipif(os.geteuid() == 0, reason="a root process removes into a read-only directory")
def test_a_revoke_that_cannot_retire_its_records_fails_and_the_next_one_finishes(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-12-revoke-retire-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        hq_alias = run.alias(run.hq)
        directory = _consent_dir(run.srv)
        directory.chmod(0o500)
        try:
            revoked = run.srv.run(["peer", "revoke", hq_alias])
            text = revoked.stdout + revoked.stderr
            assert revoked.returncode != 0 and "could not be taken out" in text, text
            assert len(_consent_records(run.srv)) == 1
        finally:
            directory.chmod(0o700)
        again = run.srv.run(["peer", "revoke", hq_alias])
        assert again.returncode == 0, again.stdout + again.stderr
        assert _consent_records(run.srv) == [], "the second revoke retired the record by name"


@MARK
@pytest.mark.timeout(900)
def test_a_revoke_while_a_card_is_open_refuses_the_message_it_asked_about(
        monkeypatch, short_root):
    """The in-flight boundary: a plain-`y` peer's message waits on srv's card; srv revokes the
    pairing; allowing the card afterwards admits nothing, hq's CLI never says admitted or
    answered, and srv's agent makes no request."""
    from test_story_26_3_conversation import _follow
    binary = _binary()
    evidence = _evidence("26-12-in-flight-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        _profile(run.srv, {run.hq_id: "allow"})
        _profile(run.hq)
        _restart(run, run.srv)
        _restart(run, run.hq)
        run.pair_with()
        srv_alias, hq_alias = run.alias(run.srv), run.alias(run.hq)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        pool, pending = _follow(run.hq, srv_alias, "in flight", "--mode", "steer", wait="40")
        _wait(lambda: (srv_writer.tick(), srv_writer.cards)[1], "srv's card for the frame", 60)
        revoked = run.srv.run(["peer", "revoke", hq_alias])
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        _wait(lambda: (srv_writer.tick("y"), pending.done())[1], "hq's CLI ending", 90)
        pool.shutdown(wait=False)
        text = pending.result().stdout + pending.result().stderr
        (evidence / "hq.send-in-flight.txt").write_text(text)
        assert f"refused by {srv_alias}: the pairing was revoked." in text, text
        assert "admitted" not in text and "answered" not in text, text
        assert _calls(evidence, "srv") == 0, "a frame whose pairing was revoked reached the model"


@MARK
@pytest.mark.timeout(900)
@pytest.mark.skipif(os.geteuid() == 0, reason="a root process reads a mode-000 file")
def test_with_no_profile_an_unreadable_t_record_asks_instead_of_refusing(
        monkeypatch, short_root):
    """The by-hand setup (no profile at all): the only `t` record cannot be read. The peer is
    not refused unseen and nothing is widened: its message waits on the writer's card, and
    declining it delivers nothing."""
    binary = _binary()
    evidence = _evidence("26-12-no-profile-unreadable-")
    OptInScenario.turns = _fresh_turns(1)
    with OptInScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair_with(srv_key="t", hq_key="t")
        srv_alias = run.alias(run.srv)
        srv_tui, srv_writer = _front(run, run.srv, "srv-writer")
        (record,) = _consent_records(run.srv)
        try:
            record.chmod(0o000)
            _declined_card(run, run.hq, srv_alias, "unreadable", srv_writer, evidence,
                           "hq.send-1", "srv", 0)
        finally:
            record.chmod(0o600)
        _taken_with_no_card(run, run.hq, srv_alias, "readable again", srv_writer, evidence,
                            "hq.send-2", "srv", 1)
