"""Story 28.8: the room outlives its creator, through the real front doors.

The three shipped daemons of the Story 28.1 witness (Kira the creator, Mina and Joon), each
with a writer control centre in a PTY driven by visible keys only, over the self-hosted loopback
relay. A room is created by Kira's form and is a room of the newest profile: it has
co-operators, a succession and an archive.

A probe of an absent authority holder runs every 30 s and the band flips after two failed
sends, so the witnesses of an absent creator wait for it in real time (the plan's 1 s probe
under the test-instrumentation build is not built: the product constant is what runs here).

The ledger rows it witnesses (plan `story-the-room-outlives-its-creator-plan.md`):
`test_appoint_withdraw` (A-1, A-16), `test_coop_removes_joon` (A-3), `test_acting_band` (A-8),
`test_unattended` (A-9), `test_succession_reaches_late_host` (A-10), `test_archive_band` (A-12).
Pearl (a fourth world paired with Mina only) is not in the 26.2 fixture; the rows that need her
(`test_coop_invites_pearl`, `test_stale_frame_after_withdrawal`) are witnessed below the screens,
in `tests/p2p/room_boundary.rs` (`coop_invite_joins_without_creator`, `withdrawn_invite_no_join`).
"""
from __future__ import annotations

import time

import pytest

from harness import stop_process_group
from room_support import (
    DECLARED, DOWN, config_text, ENTER, JOON, KIRA, MARK, MINA, _press_until, _screen_of, _wait, absent,
    ensure_door, evidence_screen, flat, members_rows, reopen_door, seen,
)
from test_story_28_1_room import (  # noqa: F401  (`short_root` is a fixture)
    ROOM, accept, all_rooms_on, fronts_of, kira_creates, pair_both, scenario, settled_invite,
    short_root,
)

BAND_WAIT = 240.0


def operator(who):
    """A member's row is found by its operator: a paired viewer reads the agent by its pairing
    alias, the operator label is the host's own word."""
    return DECLARED[who][0]


def room_of_three(run, with_observers=False):
    """Everyone paired, rooms on, Kira's room created, Mina and Joon joined."""
    pair_both(run)
    writers, observers = fronts_of(run, with_observers)
    all_rooms_on(writers)
    kira_creates(run, writers)
    for who, limit in ((MINA, "30k"), (JOON, "20k")):
        settled_invite(writers[who], 24)
        accept(writers[who], limit)
    for who in (MINA, JOON):
        _wait(lambda who=who: row_of(writers[KIRA], who), f"{who} joined", 60)
    return writers, observers


def row_of(tui, who):
    ensure_door(tui)
    if "MEMBERS" not in _screen_of(tui):
        tui.send("m")
        time.sleep(0.4)
    return next((row for row in members_rows(tui) if operator(who) in row), None)


def select_member(tui, who):
    """The members block open, the selection walked down to `who`'s row."""
    ensure_door(tui)
    if "MEMBERS" not in _screen_of(tui):
        tui.send("m")
        seen(tui, "MEMBERS", "the members block")
    agent = operator(who)
    for _ in range(6):
        rows = members_rows(tui)
        if any(row.startswith(">") and agent in row for row in rows):
            return
        tui.send(DOWN)
        time.sleep(0.3)
    raise AssertionError(f"the selection never reached {agent}\n{_screen_of(tui)}")


def stop_daemon(run, who):
    stop_process_group(run.world(who).daemon)


def band_of(tui, text, what, timeout=BAND_WAIT):
    """A fresh door until `text` is in it."""
    deadline = time.monotonic() + timeout
    while True:
        screen = flat(reopen_door(tui))
        if text in screen:
            return screen
        assert time.monotonic() < deadline, f"timed out waiting for {what}\n{_screen_of(tui)}"
        time.sleep(3)


@MARK
def test_appoint_withdraw(monkeypatch, short_root):
    """Kira makes Mina a co-operator and withdraws it; every pane shows it; a member cannot."""
    with scenario(monkeypatch, short_root, "appoint") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]

        select_member(kira, MINA)
        assert "Make co-operator" in flat(_screen_of(kira)), _screen_of(kira)
        kira.send("o")
        for who, tui in ((KIRA, kira), (MINA, mina), (JOON, joon)):
            def coop(tui=tui):
                ensure_door(tui)
                if "MEMBERS" not in _screen_of(tui):
                    tui.send("m")
                row = next((r for r in members_rows(tui) if operator(MINA) in r), "")
                return "co-operator" in row
            _wait(coop, f"{who}'s pane lists Mina as a co-operator", 60)
        evidence_screen(run.evidence, "kira.appointed", kira)

        # A member holds no such key: Joon's `o` only says why.
        ensure_door(joon)
        joon.send("o")
        seen(joon, "Only the creator makes or withdraws co-operators.", "the refusal")

        select_member(kira, MINA)
        assert "Withdraw co-operator" in flat(_screen_of(kira)), _screen_of(kira)
        kira.send("o")
        def withdrawn():
            ensure_door(mina)
            if "MEMBERS" not in _screen_of(mina):
                mina.send("m")
            row = next((r for r in members_rows(mina) if operator(MINA) in r), "")
            return row and "co-operator" not in row
        _wait(withdrawn, "Mina's pane no longer lists her as a co-operator", 60)


@MARK
def test_coop_removes_joon(monkeypatch, short_root):
    """A co-operator removes a member without the creator's vote; the creator's pane follows."""
    with scenario(monkeypatch, short_root, "coop-removes") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        select_member(kira, MINA)
        kira.send("o")
        _wait(lambda: row_with_fresh(mina, operator(MINA), "co-operator"),
              "Mina is a co-operator", 60)
        select_member(mina, JOON)
        mina.send("x")
        seen(mina, "Decision:", "the removal confirmation")
        time.sleep(0.8)
        _press_until(mina, "y", lambda s: "Decision:" not in s, "the confirmed removal")
        _wait(lambda: row_with_fresh(kira, operator(JOON), "removed"), "Kira's pane shows it",
              90)
        assert "removed" in "\n".join(r for r in members_rows(mina) if operator(JOON) in r)


def row_with_fresh(tui, agent, word):
    reopen_door(tui)
    if "MEMBERS" not in _screen_of(tui):
        tui.send("m")
        time.sleep(0.4)
    return any(word in row for row in members_rows(tui) if agent in row)


@MARK
@pytest.mark.timeout(600)
def test_acting_band(monkeypatch, short_root):
    """With Kira's daemon stopped Mina reads `You act for the room`, Joon sees the room acting
    with the creator `not reachable from here`; the creator's role is unchanged."""
    with scenario(monkeypatch, short_root, "acting") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        select_member(kira, MINA)
        kira.send("o")
        _wait(lambda: row_with_fresh(mina, operator(MINA), "co-operator"),
              "Mina is a co-operator", 60)

        stop_daemon(run, KIRA)
        mina_band = band_of(mina, "You act for the room.", "Mina's acting band")
        assert "Acting:" in mina_band and "not reachable from here" in mina_band
        joon_band = band_of(joon, "A co-operator acts for the room.", "Joon's acting band")
        assert "Acting:" in joon_band
        evidence_screen(run.evidence, "mina.acting", mina)
        evidence_screen(run.evidence, "joon.acting", joon)
        # The creator is still the creator on every pane.
        assert "you are the creator" not in joon_band


@MARK
@pytest.mark.timeout(600)
def test_unattended(monkeypatch, short_root):
    """With the creator and the only co-operator away Joon's room is unattended."""
    with scenario(monkeypatch, short_root, "unattended") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        select_member(kira, MINA)
        kira.send("o")
        _wait(lambda: row_with_fresh(joon, operator(MINA), "co-operator"),
              "Joon sees Mina as a co-operator", 60)
        stop_daemon(run, KIRA)
        stop_daemon(run, MINA)
        screen = band_of(joon, "Unattended:", "Joon's unattended band")
        assert "no co-operator is" in screen
        joon.send("a")  # the Actions list: every row that needs an authority says why
        actions = flat(seen(joon, "Invite an agent... unavailable", "Joon's Actions list"))
        assert "Invite an agent... unavailable: the room is unattended" in actions, actions
        assert "Remove a member... unavailable: the room is unattended" in actions, actions
        assert "only the creator or a co-operator" not in actions, actions
        evidence_screen(run.evidence, "joon.unattended", joon)


@MARK
def test_succession_reaches_late_host(monkeypatch, short_root):
    """Joon's daemon is down while Kira leaves for good naming Mina; Mina is the creator on
    Mina's pane; Kira's daemon stops; Joon's daemon, started afterwards, learns it from Mina."""
    with scenario(monkeypatch, short_root, "succession") as run:
        writers, _ = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        stop_daemon(run, JOON)
        ensure_door(kira)
        kira.send("L")
        card = seen(kira, "Decision:", "the successor question")
        assert "Mina, member" in flat(card) and "No successor" in flat(card), card
        evidence_screen(run.evidence, "kira.successor-card", kira)
        time.sleep(0.8)
        # The first option is Mina: the list is the current members in roster order.
        kira.send(" ")
        seen(kira, "(x) agent", "Mina chosen")
        _press_until(kira, "y", lambda s: "Decision:" not in s, "the confirmed leave")
        _wait(lambda: "creator" in (row_of(mina, MINA) or ""), "Mina is the creator", 90)
        stop_daemon(run, KIRA)

        # Joon, started afterwards, hears of it from Mina alone: Kira is gone.
        run.configs[JOON] = config_text(JOON, enabled=True)  # as the door left it
        run._daemon(run.world(JOON))
        joon = run.front(JOON)
        ensure_door(joon)
        _wait(lambda: "creator" in (row_of(joon, MINA) or ""), "Joon reads Mina as creator", 120)
        assert "creator" not in (row_of(joon, KIRA) or ""), "the former creator is still one"
        evidence_screen(run.evidence, "joon.late", joon)


@MARK
def test_archive_band(monkeypatch, short_root):
    """Kira leaves naming nobody: every pane reads the archive and is read-only."""
    with scenario(monkeypatch, short_root, "archive") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        ensure_door(kira)
        kira.send("L")
        seen(kira, "Decision:", "the successor question")
        time.sleep(0.8)
        kira.send(DOWN)
        kira.send(DOWN)
        time.sleep(0.4)
        kira.send(" ")
        seen(kira, "(x) No successor", "no successor chosen")
        _press_until(kira, "y", lambda s: "Decision:" not in s, "the confirmed archive")
        for tui in (kira, mina, joon):
            screen = band_of(tui, "This room is read-only.", "the archive band", 90)
            assert "Archived:" in screen and "[r] Say" not in screen
