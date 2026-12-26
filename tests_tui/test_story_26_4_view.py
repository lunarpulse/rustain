"""Story 26.4 slice S2: watching another host's session, through the real front doors.

Two fresh workspaces with a daemon each (srv and hq), paired through the real ceremony, and
the control centre's attached TUI in a PTY on both. srv's writer mints a view link in the
`/share` door; hq's writer pastes it, and the session reader opens on hq.

What is witnessed: the first load (history) and each live row, once; nothing of a tool's input
or result text on hq anywhere (its data, config, home, logs and every screen it painted); a
second paired host refused and the link not burned by it; the grant ending, for good, on a
revoke, on `/clear` and on sharing turned off; a partition shown as Disconnected and
never as ended (its recovery is witnessed in-process: see the partition case); the reader outliving srv's detached writer; 80x24 and 60x16.

What these cases cannot show, and where it is proved instead: the fence anchors, the claim
deadline and the cursor and credit rules are in `share::issuer::tests`, `share::feed::tests`
and `share::holder::tests`; a raw share frame from a peer that is not paired is in
`tests/p2p/share_door.rs`.

Run by hand (the `native_nightly` lane): `cd tests_tui && python -m pytest test_story_26_4_view.py -q`
"""
from __future__ import annotations

import json
import os
import re
import signal
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from test_story_26_2_pairing import (
    MARK, PRESS, _binary, _evidence, _press_until, _screen_of, _wait, short_root,  # noqa: F401
)
from test_story_26_3_conversation import (
    ConversationScenario, _answer_cards, _cli_send, _says, _text_turn, _tool_turn, _typed,
)
from test_story_26_4_issuer import _open_door

LINK_RE = re.compile(r"rustain://watch/v1\.[0-9a-f]{68}\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}")
HISTORY = "HISTORY-SENTINEL"
LIVE = "LIVE-SENTINEL"
# What must never leave srv: a tool's input and its result text, in history and live.
FORBIDDEN = ["INPUT-SENTINEL-HIST", "RESULT-SENTINEL", "LIVE-INPUT-SENTINEL", "LIVE-RESULT-SENTINEL"]


def _flat(tui) -> str:
    return " ".join(_screen_of(tui).split())


def _history_turns():
    return [
        _tool_turn("Summarize history", "Bash", {
            "command": "printf 'RESULT-%s' SENTINEL # INPUT-SENTINEL-HIST",
            "description": "print a word"}),
        _text_turn("RESULT-SENTINEL", f"{HISTORY} answer"),
    ]


def _live_turns():
    return [_text_turn("Second request", f"{LIVE} answer")]


def _live_tool_turns():
    return [
        _tool_turn("Second request", "Bash", {
            "command": "printf 'LIVE-RESULT-%s' SENTINEL # LIVE-INPUT-SENTINEL",
            "description": "print another word"}),
        _text_turn("LIVE-RESULT-SENTINEL", f"{LIVE} answer"),
    ]


def _ask(evidence, tui, name, prompt, done, asked, last, timeout=150):
    """The writer gives its agent a task and answers what the product asks of any writer
    until the agent's words `done` are on screen."""
    _typed(tui, prompt)
    tui.send("\r")
    _wait(lambda: (_answer_cards(evidence, asked, last, name, tui), done in _flat(tui))[1],
          f"{name}'s answer {done}", timeout)


def _share_on(tui, needle="Sharing is on."):
    _open_door(tui)
    tui.send("t")
    _says(tui, needle, "sharing turned on", 45)
    tui.send("\x1b")
    time.sleep(0.5)


def _mint_link(tui, evidence, name, audience=None):
    """srv's door: mint a view link and read it off the screen, then close the door (which
    forgets it). With several paired hosts the door is opened for one by its alias."""
    if audience:
        _typed(tui, f"/share {audience}")
        _press_until(tui, "\r", lambda screen: "Sharing is" in " ".join(screen.split()),
                     "the share door")
    else:
        _open_door(tui)
    tui.send("v")
    screen = _says(tui, "It is shown once", "the minted link", 45)
    rows = [line.strip().strip("│").strip() for line in screen.splitlines() if "│" in line]
    found = LINK_RE.search("".join(rows))
    assert found, screen
    (evidence / f"{name}.door-minted.screen.txt").write_text(LINK_RE.sub("<link>", screen))
    tui.send("\x1b")
    time.sleep(0.5)
    return found.group(0)


def _paste(tui, link):
    tui.send(PRESS.format(link))


def _grep_absent(run, evidence, needles):
    """None of `needles` is on any surface of hq: its workspace, home, data, config, logs and
    every screen its TUIs painted."""
    raw = [needle.encode() for needle in needles]
    found = []
    roots = [run.hq.ws, run.hq.home, Path(run.hq.env["RUSTAIN_DATA_DIR"]),
             Path(run.hq.env["RUSTAIN_CONFIG_DIR"])]
    files = [path for root in roots if root.exists() for path in root.rglob("*")]
    files += [path for path in evidence.glob("hq*")]
    for path in files:
        try:
            if path.is_file() and not path.is_symlink() and path.stat().st_size < 64 * 1024 * 1024:
                data = path.read_bytes()
                if any(needle in data for needle in raw):
                    found.append(str(path))
        except OSError:
            continue
    assert not found, f"a tool's input or result reached hq: {found}"


class Watch:
    """The common first half: both writers attached, sharing on at both hosts, srv's agent has
    answered one request (with a tool call), a link minted and pasted on hq, and the first load
    shown."""

    def __init__(self, run, evidence, live_turns):
        self.run, self.evidence = run, evidence
        self.asked, self.last = [], {}
        self.srv = run.front(run.srv, True, "srv-writer")
        self.hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        _share_on(self.hq)
        _share_on(self.srv)
        _ask(evidence, self.srv, "srv", "Summarize history now.", HISTORY, self.asked, self.last)
        self.link = _mint_link(self.srv, evidence, "srv")
        _paste(self.hq, self.link)
        screen = _says(self.hq, HISTORY, "the first load on hq", 90)
        (evidence / "hq.first-load.screen.txt").write_text(screen)
        assert "VIEW ONLY" in " ".join(screen.split())
        _says(self.hq, "Live.", "the reader live", 60)

    def live_request(self, prompt="Second request now."):
        _ask(self.evidence, self.srv, "srv", prompt, LIVE, self.asked, self.last)


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_a_view_link_shows_the_history_then_each_live_row_once_and_no_tool_text_reaches_hq(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-view-{width}x{height}-")
    ConversationScenario.turns = {"srv": _history_turns() + _live_tool_turns()}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        watch = Watch(run, evidence, None)
        assert FORBIDDEN[1] not in _flat(watch.hq)
        watch.live_request()
        screen = _says(watch.hq, LIVE, "the live row on hq", 90)
        (evidence / "hq.live.screen.txt").write_text(screen)
        time.sleep(2.0)
        assert _flat(watch.hq).count(LIVE) == 1, "a live row is shown once"
        # The tool's own words are srv's alone: hq's reader names the tool, nothing else.
        _grep_absent(run, evidence, FORBIDDEN)
        # The control: the public sentinels are on hq's screens (the scan could see them).
        assert HISTORY.encode() in (evidence / "hq-writer.terminal.txt").read_bytes()


@MARK
@pytest.mark.timeout(900)
def test_a_second_paired_host_holding_the_link_is_refused_and_does_not_burn_it(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-view-second-holder-")
    ConversationScenario.turns = {"srv": _history_turns()}
    monkeypatch.setattr(ConversationScenario, "third_peer", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        run.pair_second()
        asked, last = [], {}
        srv = run.front(run.srv, True, "srv-writer")
        hq = run.front(run.hq, True, "hq-writer")
        hq2 = run.front(run.hq2, True, "hq2-writer")
        time.sleep(1.5)
        for tui in (hq, hq2, srv):
            _share_on(tui)
        link = _mint_link(srv, evidence, "srv", audience=run.alias(run.hq))
        _paste(hq2, link)
        refused = _says(hq2, "That link is not for this host.", "hq2 refused", 90)
        (evidence / "hq2.refused.screen.txt").write_text(LINK_RE.sub("<link>", refused))
        assert HISTORY not in _flat(hq2)
        # The link was not burned by the wrong host: its own audience still opens it.
        _paste(hq, link)
        _says(hq, "Live.", "hq's reader live", 90)


def _end_cases():
    return [
        ("revoke", "Ended: the host revoked this link."),
        ("clear", "Ended: the watched session ended."),
        ("off", "Ended: the host turned sharing off."),
    ]


def _old_link_words(how):
    """What the same link says when pasted again: with sharing off the host says so first."""
    return "Sharing is off on srv." if how == "off" else "no longer opens anything"


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("how,words", _end_cases(), ids=[c[0] for c in _end_cases()])
def test_the_grant_ends_for_good_on_a_revoke_a_clear_or_sharing_turned_off(
        monkeypatch, short_root, how, words):
    binary = _binary()
    evidence = _evidence(f"26-4-view-end-{how}-")
    ConversationScenario.turns = {"srv": _history_turns() + _live_turns()}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        watch = Watch(run, evidence, None)
        if how == "revoke":
            _open_door(watch.srv)
            watch.srv.send("x")
            time.sleep(0.8)
            watch.srv.send("x")
        elif how == "clear":
            _typed(watch.srv, "/clear")
            _press_until(watch.srv, "\r", lambda s: "/clear" not in s.split("Message")[-1],
                         "the clear taken")
        else:
            _open_door(watch.srv)
            watch.srv.send("T")
        ended = _says(watch.hq, words, f"hq's reader ended by {how}", 90)
        (evidence / f"hq.ended-{how}.screen.txt").write_text(ended)
        assert "Disconnected" not in _flat(watch.hq)
        # For good: the same link, pasted again, opens nothing.
        watch.hq.send("\x1b")
        time.sleep(0.5)
        _paste(watch.hq, watch.link)
        again = _says(watch.hq, _old_link_words(how), "the old link opens nothing", 90)
        (evidence / "hq.old-link.screen.txt").write_text(LINK_RE.sub("<link>", again))


@MARK
@pytest.mark.timeout(900)
def test_a_partition_shows_disconnected_and_keeps_what_arrived_never_ended(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-view-partition-")
    ConversationScenario.turns = {"srv": _history_turns() + _live_turns()}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        watch = Watch(run, evidence, None)
        # srv's daemon stops answering (its process is stopped): from hq it is a partition.
        srv_daemon = run.srv.daemon.pid
        os.kill(srv_daemon, signal.SIGSTOP)
        try:
            # A reader nobody talks to asks again by itself; the failed ask is the break.
            frozen = _says(watch.hq, "Disconnected", "hq's reader notices the break", 120)
            (evidence / "hq.disconnected.screen.txt").write_text(frozen)
            assert "Ended:" not in _flat(watch.hq), "a break is never an end"
            assert HISTORY in _flat(watch.hq), "what arrived stays on screen"
        finally:
            # Only so that teardown finds a running process: a daemon that is resumed after being
            # frozen dies of SIGPIPE on its first write to a peer that gave up (`main.rs` restores
            # SIGPIPE's default), so recovery cannot be shown with a frozen real daemon. Recovery
            # and "no repeat" are witnessed in-process, between two real hosts, by
            # `share_compose::tests::a_partition_is_disconnected_not_ended_and_a_resume_continues_without_repeating`.
            os.kill(srv_daemon, signal.SIGCONT)


@MARK
@pytest.mark.timeout(900)
def test_the_reader_outlives_srvs_detached_writer(monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-view-detach-")
    ConversationScenario.turns = {"srv": _history_turns() + _live_turns()}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        watch = Watch(run, evidence, None)
        watch.srv.stop()  # srv's writer detaches; its daemon and the grant stay
        time.sleep(2.0)
        assert "Ended:" not in _flat(watch.hq)
        again = run.front(run.srv, True, "srv-writer-2")
        time.sleep(1.5)
        watch.srv = again
        watch.live_request()
        _says(watch.hq, LIVE, "the live row from srv's second writer", 120)
        assert "Ended:" not in _flat(watch.hq)


@MARK
@pytest.mark.timeout(900)
def test_another_partys_message_in_srvs_session_never_reaches_hq_as_text(
        monkeypatch, short_root):
    """F264S2-1: a third paired host messages srv and srv's agent answers it. The third host's
    words reach no surface of hq (its data, config, logs and every screen), on the first load.
    On this path the daemon's transcript holds only the framing notice for the message, so the
    reader shows that notice; a row carrying the peer-text mark (a peer session's own rows, a
    local session, a room) is shown as `peer` with one fixed sentence, which the unit test
    `another_partys_text_is_a_peer_row_of_one_fixed_sentence_and_never_crosses_live` proves."""
    binary = _binary()
    evidence = _evidence("26-4-view-other-party-")
    other = "OTHER-PARTY-SENTINEL"
    ConversationScenario.turns = {"srv": [_text_turn("A message from a paired peer",
                                                     f"{HISTORY} answer")]}
    monkeypatch.setattr(ConversationScenario, "third_peer", True)
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        run.pair_second()
        asked, last = [], {}
        srv = run.front(run.srv, True, "srv-writer")
        hq = run.front(run.hq, True, "hq-writer")
        time.sleep(1.5)
        for tui in (hq, srv):
            _share_on(tui)
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(_cli_send, run.hq2, run.alias(run.srv),
                                  f"{other} please read this", wait="40")
            _wait(lambda: (_answer_cards(evidence, asked, last, "srv", srv), pending.done())[1],
                  "hq2's message taken in", 150)
            assert "admitted" in (pending.result().stdout + pending.result().stderr)
        _wait(lambda: HISTORY in _flat(srv), "srv's agent answering", 90)
        link = _mint_link(srv, evidence, "srv", audience=run.alias(run.hq))
        _paste(hq, link)
        screen = _says(hq, HISTORY, "the first load on hq", 90)
        (evidence / "hq.first-load.screen.txt").write_text(screen)
        assert other not in " ".join(screen.split())
        _grep_absent(run, evidence, [other])
