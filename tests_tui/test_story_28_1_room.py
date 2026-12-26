"""Story 28.1 S8 unit C: a room of three, through the real front doors.

Three shipped daemons (Kira = the 26.2 server, Mina and Joon = two control centres) talk over
the self-hosted loopback relay of `rustain relay pair-local`. Kira pairs with Mina and with
Joon through the shipped `rustain pair`; Mina and Joon are never paired with each other. Each
operator is a control centre in a PTY, driven by visible keys only, and each has a second,
read-only attach (the observer) beside the writer. Only the provider boot probes are stubbed;
nothing is injected into any TUI state, no key is written to a socket, and a room is never
created by anything but the form of the writer.

This is a **one-host** witness, like the 26.2 and 26.3 ones: it measures nothing about NAT or
two machines.

The ledger rows it witnesses (plan `story-a-room-of-three-plan.md`): `test_three_join`,
`test_introducer`, `test_off_layers`, `test_decline`, `test_price`, `test_leave`.
"""
from __future__ import annotations

import re
import time

import pytest

from room_support import (
    CTRL_X, DECLARED, ENTER, ESC, JOON, KIRA, MARK, MINA, PRICED_MODEL, UNPRICED_MODEL,
    RoomScenario, _binary, _evidence, _press_until, _screen_of, _wait, absent, accept_with_limit,
    close_door, config_text, create_room, ensure_door, evidence_screen, explicit_file, flat,
    members_rows, open_door, reopen_door, fold_members, fresh_row, open_invite_card, seen, sha, short_root, submit_form, turn_rooms_on,
    type_into, SHIFT_TAB,
)  # noqa: F401  (`short_root` is a fixture)

ROOM = "auth-flow"
TOPIC = "Fix the login bug"
SIZES = [(80, 24), (60, 16), (120, 36)]
SIZE_IDS = ["80x24", "60x16", "120x36"]
WAITING = "decision waiting for the writer"


def scenario(monkeypatch, root, prefix, width=80, height=24, **kwargs):
    evidence = _evidence(f"28-1-{prefix}-{width}x{height}-")
    configs = kwargs.pop("configs", None)
    if configs is None:
        configs = {who: config_text(who) for who in (KIRA, MINA, JOON)}
    return RoomScenario(_binary(), evidence, root, monkeypatch, width, height,
                        configs=configs, **kwargs)


def fronts_of(run, with_observers=True):
    """A writer and an observer for each operator; the writer attaches first."""
    writers = {who: run.front(who) for who in (KIRA, MINA, JOON)}
    observers = {who: run.front(who, observer=True) for who in writers} if with_observers else {}
    return writers, observers


def all_rooms_on(writers):
    for tui in writers.values():
        open_door(tui)
        turn_rooms_on(tui)
        close_door(tui)


def pair_both(run):
    run.pair(MINA)
    run.pair(JOON)
    assert run.peers_of(KIRA) == sorted([run.alias(MINA), run.alias(JOON)])
    assert run.peers_of(MINA) == [run.alias(KIRA)]
    assert run.peers_of(JOON) == [run.alias(KIRA)]


def kira_creates(run, writers, budget=("", "100k"), limit=("", "50k"), invite=(MINA, JOON)):
    tui = writers[KIRA]
    open_door(tui)
    create_room(tui, ROOM, TOPIC, budget, limit, [run.alias(who) for who in invite])
    submit_form(tui)
    return seen(tui, f"Room > {ROOM}", "Kira's room")


def settled_invite(tui, height):
    """The first paint of the card, then out of its 500 ms inert interval."""
    open_invite_card(tui)
    time.sleep(0.8)
    return _screen_of(tui)


def accept(tui, limit="30k"):
    accept_with_limit(tui, limit)
    absent(tui, "Decision: Room invite", "the card closed")


def row_with(tui, needle):
    return next((row for row in members_rows(tui) if needle in row), None)


def observer_is_inert(observer, keys="tnTiWy\r"):
    """No composer, no action: the keys of every action do nothing on a read-only screen.
    (A toast may appear on its own; so the check is on what a key could have opened.)"""
    time.sleep(0.5)
    for key in keys:
        observer.send(key)
        time.sleep(0.05)
    time.sleep(0.6)
    after = flat(_screen_of(observer))
    for opened in ("Room > New room", "Decision: Room", "Decision: Turn", "Say to the room.",
                   "Say:", "Leave ",
                   "Remove "):
        assert opened not in after.replace("Leave the room", ""), (
            f"{opened!r} opened on an observer's screen:\n{after}")
    # The rail is the rows that start at the box edge with a key; a body row starts "  │ ".
    rail = flat("\n".join(row for row in _screen_of(observer).splitlines()
                         if re.match(r"^\s*│\[", row)))
    for word in ("[t] Turn on", "[n] New room", "[i] Invite", "[r] Say", "[y] Accept",
                 "[L] Leave", "[x] Remove"):
        assert word not in rail, f"{word!r} is on an observer's rail: {rail}"


def room_of_three(run, with_observers=True):
    """Everyone paired, rooms on, Kira's room created, Mina and Joon joined."""
    pair_both(run)
    writers, observers = fronts_of(run, with_observers)
    all_rooms_on(writers)
    kira_creates(run, writers)
    for who, limit in ((MINA, "30k"), (JOON, "20k")):
        settled_invite(writers[who], 24)
        accept(writers[who], limit)
    for who in (MINA, JOON):
        _wait(lambda who=who: row_with(writers[KIRA], f"[{DECLARED[who][2]}]"), f"{who} joined", 60)
    return writers, observers


# ── R1: create, invite, terms, own limit, confirmed join ─────────────────────────────────────


@MARK
@pytest.mark.parametrize("width,height", SIZES, ids=SIZE_IDS)
def test_three_join(monkeypatch, short_root, width, height):
    """Kira creates the room alone, invites both paired agents with a required own limit of her
    own; each invite arrives without taking the composer, is inert for 500 ms, and a confirmed
    join lists all three with their operators on all three screens."""
    roomy = height >= 24
    with scenario(monkeypatch, short_root, "three-join", width, height) as run:
        pair_both(run)
        writers, observers = fronts_of(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        all_rooms_on(writers)

        # The creator is alone; the form has its fields and the picker lists both paired agents.
        screen = open_door(kira)
        assert "You are not in a room." in flat(screen) and "[n] New room" in flat(screen)
        kira.send("n")
        form = seen(kira, "Room > New room", "the form")
        for word in ("Name", "Topic", "Budget", "Your limit"):
            assert word in form, form
        _wait(lambda: "Looking for paired agents" not in flat(_screen_of(kira)), "the picker")
        form = _screen_of(kira)
        if roomy:
            for who in (MINA, JOON):
                assert run.alias(who) in form, form
        kira.send(ESC)
        seen(kira, "You are not in a room.", "the form cancelled, nothing created")

        # An own limit is required: the daemon refuses the form without one, the text stays.
        create_room(kira, ROOM, TOPIC, ("", "100k"), ("", ""),
                    [run.alias(MINA), run.alias(JOON)])
        assert "Create and invite 2" in flat(_screen_of(kira))
        submit_form(kira)
        refused = seen(kira, "Your own limit needs tokens or money.", "the own-limit refusal")
        assert "Room > auth-flow" not in refused and "Create and invite 2" in flat(refused)
        kira.send(SHIFT_TAB)  # from the picker back to the tokens of the own limit
        type_into(kira, "50k")
        submit_form(kira)
        seen(kira, f"Room > {ROOM}", "the room")
        created = flat(_screen_of(kira))
        assert "you created it" in created and "kira-agent (you)" in created
        evidence_screen(run.evidence, "kira.created", kira)

        # Mina is typing; the invite arrives behind her draft.
        mina_door_closed = _screen_of(mina)
        assert "Inspector: Room" not in mina_door_closed
        for who in (MINA, JOON):
            open_door(observers[who])
            seen(observers[who], f"1 {WAITING}", f"{who}'s observer count")
            counts = flat(_screen_of(observers[who]))
            assert run.alias(KIRA) not in counts and ROOM not in counts, counts

        mina.send("draft for mina")
        seen(mina, "draft for mina", "Mina's draft")
        open_invite_card(mina)
        painted = time.monotonic()
        mina.send("l")  # a key inside the card's first 500 ms is dropped, never replayed
        early = _screen_of(mina)
        if roomy and time.monotonic() - painted < 0.2:
            assert "Limit: " not in early, "the card took a key at its first paint"
        time.sleep(0.8)
        flat_card = flat(_screen_of(mina))
        assert "Decision: Room invite" in flat_card
        assert run.alias(KIRA) in flat_card and "unverified" in flat_card
        if roomy:
            assert "kira-agent (Kira, creator)" in flat_card, flat_card
            assert f"Room {ROOM}" in flat_card and "Budget" in flat_card
        # The dropped `l` left no field open; the limit is set now, then accepted.
        accept(mina, "30k")
        assert "Inspector: Room" not in _screen_of(mina), "accepting leaves the Stage alone"
        assert "draft for mina" in flat(_screen_of(mina)), "the draft survived the arrival"
        if roomy:
            _wait(lambda: row_with(kira, f"[{DECLARED[MINA][2]}]"), "Mina's join on Kira's screen", 60)
        else:  # the members block is taller than 16 rows; the chip line says it
            absent(kira, f"{run.alias(MINA)} (invited)", "Mina's join on Kira's screen", 60)

        settled_invite(joon, height)
        accept(joon, "20k")
        evidence_screen(run.evidence, "mina.accepted", mina)

        # Three lists, each with all three operators.
        for who in (KIRA, MINA, JOON):
            ensure_door(writers[who])
            if not roomy:
                continue  # the block is taller than 16 rows; its rows scroll out of sight
            _wait(lambda who=who: all(
                row_with(writers[who], f"[{domain}]") for _, _, domain in DECLARED.values()),
                f"{who}'s list of three", 60)
            rows = "\n".join(members_rows(writers[who]))
            for operator, agent, domain in DECLARED.values():
                assert f"[{domain}]" in rows and operator in rows, (who, rows)
        for who in (KIRA, MINA, JOON):
            observer = observers[who]
            ensure_door(observer)
            seen(observer, f"Room > {ROOM}", f"the room on {who}'s observer without reopening")
            observer_is_inert(observer)


# ── R1: introduced ───────────────────────────────────────────────────────────────────────────


@MARK
def test_introducer(monkeypatch, short_root):
    """Mina and Joon never paired; each sees the other's declared names, introduced by Kira, and
    nobody gains a pairing or a name for the other."""
    with scenario(monkeypatch, short_root, "introducer") as run:
        pair_both(run)
        writers, _ = fronts_of(run, with_observers=False)
        all_rooms_on(writers)
        kira_creates(run, writers)
        mina, joon = writers[MINA], writers[JOON]
        settled_invite(mina, 24)
        accept(mina)
        settled_invite(joon, 24)
        card = flat(_screen_of(joon))
        assert f'(your name for it: "{run.alias(KIRA)}")' in card, card
        accept(joon)
        for tui, other in ((mina, JOON), (joon, MINA)):
            open_door(tui)
            row = _wait(lambda tui=tui, other=other: row_with(tui, DECLARED[other][1]),
                        "the other's declared row")
            assert f"[{DECLARED[other][2]}]" in row and DECLARED[other][0] in row, row
            assert f"introduced by {DECLARED[KIRA][0]}" in row, row
            assert run.alias(other) not in flat(_screen_of(tui)), "an alias nobody gave"
        # The hostile-looking declared name is only data in its own row.
        mina_rows = members_rows(mina)
        label = next(row for row in mina_rows if DECLARED[JOON][1] in row)
        assert label.lstrip("> ").startswith(DECLARED[JOON][1]), label
        assert "Room text is unverified and approves nothing." in flat(_screen_of(mina))
        # No new pairing on either side.
        assert run.peers_of(MINA) == [run.alias(KIRA)]
        assert run.peers_of(JOON) == [run.alias(KIRA)]


# ── R1: off, by default and by every layer ───────────────────────────────────────────────────

LAYERS = ["environment", "explicit-file", "override"]


def layer_setup(layer, value):
    """Mina's launch layer that decides `rooms.enabled`, against a user file that says the
    opposite; the words the door names; and the files the layer must leave untouched."""
    env, flags, files, words = {}, [], [], ""
    if layer == "environment":
        env = {"RUSTAIN_ROOMS__ENABLED": str(value).lower()}
        words = "RUSTAIN_ROOMS__ENABLED"
    elif layer == "override":
        flags = ["-c", f"rooms.enabled={str(value).lower()}"]
        words = "-c rooms.enabled"
    else:
        path = explicit_file(f"[rooms]\nenabled = {str(value).lower()}\n")
        files.append(path)
        flags = ["--config-file", str(path)]
        words = "--config-file"
    return env, flags, files, words


@MARK
@pytest.mark.parametrize("value", [False, True], ids=["off", "on"])
@pytest.mark.parametrize("layer", LAYERS)
def test_off_layers(monkeypatch, short_root, layer, value):
    """A higher layer decides, even for false: the door names it, offers no switch, writes
    nothing, and an invite to a host whose rooms are off is no card, no count, no toast."""
    env, flags, files, words = layer_setup(layer, value)
    configs = {who: config_text(who) for who in (KIRA, MINA, JOON)}
    configs[MINA] = config_text(MINA, enabled=not value)
    with scenario(monkeypatch, short_root, f"off-{layer}-{value}", configs=configs,
                  env={MINA: env}, flags={MINA: flags}, third=False) as run:
        try:
            if not value:
                run.pair(MINA)  # a writer attached first would leave the ceremony read-only
            user = run.user_config(MINA)
            kept = {path: sha(path) for path in [user, *files]}
            mina = run.front(MINA)
            observer = run.front(MINA, observer=True)
            screen = flat(open_door(mina))
            state = "on" if value else "off"
            assert f"Rooms are {state}, set by {words}" in screen, screen
            assert "Change it there, then restart rustain." in screen
            assert "[t] Turn on" not in screen and "[T] Turn off" not in screen
            mina.send("t")
            if not value:
                mina.send("n")  # with rooms on, `n` is the real New room
            time.sleep(0.8)
            after = flat(_screen_of(mina))
            assert "Decision: Turn rooms on" not in after
            assert value or "Room > New room" not in after
            assert f"set by {words}" in after
            assert {path: sha(path) for path in kept} == kept, "a layer file was written"
            ensure_door(observer)
            assert "[t]" not in flat(_screen_of(observer))
            if value:
                return
            # The invite to a host whose rooms are off: nothing on Mina's side, a named state on
            # Kira's.
            kira = run.front(KIRA)
            open_door(kira)
            turn_rooms_on(kira)
            close_door(kira)
            open_door(kira)
            create_room(kira, ROOM, TOPIC, ("", "100k"), ("", "50k"), [run.alias(MINA)])
            submit_form(kira)
            seen(kira, f"Room > {ROOM}", "Kira's room")
            _wait(lambda: row_with(kira, "rooms off on their side"), "Kira's row for Mina", 60)
            mina.send(CTRL_X)
            time.sleep(0.2)
            mina.send("q")
            time.sleep(0.8)
            queue = flat(_screen_of(mina))
            assert "Room invite" not in queue and ROOM not in queue and TOPIC not in queue
            assert WAITING not in flat(_screen_of(observer)) and "decisions waiting" not in queue
        finally:
            for path in files:
                path.unlink(missing_ok=True)


@MARK
def test_off_by_default_then_confirmed_on(monkeypatch, short_root):
    """A user file that says off: the door offers `t`, a direct New room does nothing, the
    confirmation writes only that key, and the retried New room succeeds."""
    configs = {MINA: config_text(MINA, enabled=False)}
    with scenario(monkeypatch, short_root, "off-user", configs=configs, third=False) as run:
        mina = run.front(MINA)
        observer = run.front(MINA, observer=True)
        user = run.user_config(MINA)
        screen = flat(open_door(mina))
        assert "Rooms are off. Your rustain neither creates rooms nor receives invites." in screen
        assert "[t] Turn on" in screen
        mina.send("n")
        time.sleep(0.6)
        assert "Room > New room" not in flat(_screen_of(mina)), "a form with rooms off"
        before = user.read_text()
        open_door(observer)
        assert "[t] Turn on" not in flat(_screen_of(observer))
        observer.send("t")
        time.sleep(0.6)
        assert "Decision" not in flat(_screen_of(observer)) and user.read_text() == before
        mina.send("t")
        confirmation = seen(mina, "Decision: Turn rooms on", "the confirmation")
        assert "Sets `enabled = true` under `[rooms]`" in flat(confirmation) or \
            "enabled = true" in flat(confirmation)
        _press_until(mina, "y", lambda s: "You are not in a room." in flat(s), "turned on")
        after = user.read_text()
        assert "enabled = true" in after and "enabled = false" not in after
        assert 'operator = "Mina"' in after and 'agent = "mina-agent"' in after
        create_room(mina, "solo", "alone", ("", "10k"), ("", "5k"))
        submit_form(mina)
        seen(mina, "Room > solo", "the retried room")


# ── R1: decline ──────────────────────────────────────────────────────────────────────────────


@MARK
def test_decline(monkeypatch, short_root):
    """Esc is Later: the card stays counted and Kira still sees a waiting invite. An explicit
    decline closes it, Kira's row says declined, and Joon's invite is untouched."""
    with scenario(monkeypatch, short_root, "decline") as run:
        pair_both(run)
        writers, observers = fronts_of(run)
        all_rooms_on(writers)
        kira_creates(run, writers)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        open_door(observers[MINA])
        seen(observers[MINA], f"1 {WAITING}", "the observer's count")

        settled_invite(mina, 24)
        mina.send(ESC)
        absent(mina, "Decision: Room invite", "Later closes the frame")
        open_door(observers[MINA])
        seen(observers[MINA], f"1 {WAITING}", "still counted after Later")
        waiting = _wait(lambda: row_with(kira, "invited, waiting"), "Kira's waiting row", 60)
        assert waiting

        settled_invite(mina, 24)
        _press_until(mina, "n", lambda s: "Decision: Room invite" not in s, "the decline")
        declined = _wait(lambda: row_with(kira, "declined"), "Kira's declined row", 60)
        assert run.alias(MINA) in declined, declined
        assert row_with(kira, "invited, waiting") and run.alias(JOON) in row_with(
            kira, "invited, waiting")
        open_door(observers[MINA])
        absent(observers[MINA], WAITING, "no decision left for Mina")
        # Joon's invite is still there, undecided.
        card = settled_invite(joon, 24)
        assert "Decision: Room invite" in flat(card)


# ── R1: unknown price ────────────────────────────────────────────────────────────────────────

PRICES = [(("$2", ""), False), (("$2", "100k"), False), (("", "100k"), True)]


@MARK
@pytest.mark.parametrize("budget,joins", PRICES, ids=["money-only", "mixed", "tokens-only"])
def test_price(monkeypatch, short_root, budget, joins):
    """Kira's route is priced and Mina's is not: a money-only or mixed budget cannot be joined
    by Mina and `y` decides nothing; a token-only budget is accepted."""
    configs = {
        KIRA: config_text(KIRA, model=PRICED_MODEL),
        MINA: config_text(MINA, model=UNPRICED_MODEL),
    }
    with scenario(monkeypatch, short_root, "price", configs=configs, third=False) as run:
        run.pair(MINA)
        writers = {who: run.front(who) for who in (KIRA, MINA)}
        all_rooms_on(writers)
        kira, mina = writers[KIRA], writers[MINA]
        open_door(kira)
        create_room(kira, ROOM, TOPIC, budget, ("", "50k"), [run.alias(MINA)])
        submit_form(kira)
        seen(kira, f"Room > {ROOM}", "Kira's room")
        card = flat(settled_invite(mina, 24))
        if not joins:
            assert "your model has no known price here" in card, card
            for _ in range(3):
                mina.send("y")
                time.sleep(0.7)
            assert "Decision: Room invite" in flat(_screen_of(mina)), "y decided a blocked card"
            time.sleep(1.0)
            assert not row_with(kira, f"[{DECLARED[MINA][2]}]"), "Mina joined a money budget"
            waiting = row_with(kira, "invited, waiting")
            assert waiting and run.alias(MINA) in waiting, waiting
            # A money limit is refused on the card too; a token limit is no way around it.
            return
        accept(mina, "30k")
        _wait(lambda: row_with(kira, f"[{DECLARED[MINA][2]}]"), "Mina's join", 60)


# ── R1: leave; R2: the record, its labels and its audiences ──────────────────────────────────


def say(tui, text, paste=False):
    """`r`, the text in the Say draft (apart from the composer), Enter."""
    tui.send("r")
    time.sleep(0.3)
    if paste:
        tui.send("\x1b[200~" + text + "\x1b[201~")
    else:
        type_into(tui, text)
    tui.send(ENTER)
    # The draft is sent when its row says "Say to the room." again; a key before that is lost.
    _wait(lambda: "Say:" not in flat(_screen_of(tui)) and "Say (draft" not in flat(
        _screen_of(tui)), "the Say draft sent", 30)
    time.sleep(0.5)


@MARK
def test_leave(monkeypatch, short_root):
    """The creator has no leave and no remove; Mina confirms her own leave with no vote from
    Kira, keeps a read-only copy, and Kira's next post never reaches it."""
    with scenario(monkeypatch, short_root, "leave") as run:
        writers, observers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]

        # A creator of a room that has succession is asked whom to leave it to, and `n` stays:
        # nothing is written. (Story 28.8: before it, `L` opened nothing.)
        ensure_door(kira)
        kira.send("L")
        asked = seen(kira, "Decision:", "the creator's successor question")
        assert "Leave auth-flow for good?" in flat(asked), asked
        time.sleep(0.8)
        _press_until(kira, "n", lambda screen: "Decision:" not in screen, "the stay")
        after = flat(_screen_of(kira))
        assert f"Room > {ROOM}" in after, after
        assert row_with(kira, "kira-agent") and "left the room" not in "\n".join(members_rows(kira))
        kira.send("x")  # the selected row is hers
        time.sleep(0.9)
        assert "Decision:" not in flat(_screen_of(kira))

        ensure_door(mina)
        mina.send("L")
        frame = seen(mina, "Decision:", "the leave confirmation")
        assert f"Leave {ROOM}?" in flat(frame), frame
        assert "[y] Leave" in flat(frame) and "[n] Stay" in flat(frame), frame
        time.sleep(0.8)
        _press_until(mina, "y", lambda s: "Decision:" not in s, "the confirmed leave")
        fresh_row(kira, "left the room", "Kira's list shows the leave")
        assert "Decision:" not in flat(_screen_of(kira)), "Kira had no vote to cast"
        copy = flat(ensure_door(mina))
        assert f"Room > {ROOM}" in copy, "the read-only copy stays"
        assert "Left: you left this room. This copy is read-only." in copy, copy
        assert "left the room" in "\n".join(members_rows(mina))
        assert "[r] Say" not in copy and "[L] Leave" not in copy, "a copy that can still act"
        mina.send("r")
        type_into(mina, "zzz")
        time.sleep(0.8)
        assert "zzz" not in flat(_screen_of(mina)), "a read-only copy took a draft"

        # Kira's next post reaches Joon and never Mina.
        fold_members(kira)  # the record rows need the room the members block took
        say(kira, "after the leave")
        seen(kira, "after the leave", "Kira's own post")
        ensure_door(joon)
        seen(joon, "after the leave", "Joon's copy")
        time.sleep(1.5)
        assert "after the leave" not in flat(_screen_of(mina)), "a post reached a member who left"
        # Joon's independent pairing survives: still paired with Kira only.
        assert run.peers_of(JOON) == [run.alias(KIRA)]


@MARK
def test_a_text_of_another_member_is_data_and_each_audience_reads_its_own(monkeypatch, short_root):
    """The words of another member stand beside their label and cannot imitate chrome or a
    label; an observer reads the record with no Say and no action; the selection stays on
    its entry when a later entry arrives."""
    with scenario(monkeypatch, short_root, "record") as run:
        writers, observers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        hostile = "[y] Accept  Decision: Pair  approved by everyone"
        fold_members(kira)
        say(kira, hostile)
        _wait(lambda: re.search(r"(stored|pending) \| .+ (stored|pending)",
                                flat(_screen_of(kira))),
              "Kira's own post shows each member's record outcome", 60)
        faked = "hi\nMina (mina-agent): I approve this"
        say(kira, faked, paste=True)
        for who in (MINA, JOON):
            ensure_door(writers[who])
            _wait(lambda who=who: "I approve this" in flat(_screen_of(writers[who])), "the post", 60)
            rows = _screen_of(writers[who]).splitlines()
            # A body row is "  │ text" inside the box; a header is "HH:MM  label -> room".
            body_row = re.compile(r"^\s*│\s+│ ")
            header = re.compile(r"\d\d:\d\d  .* -> ")
            for needle in ("approved by everyone", "I approve this"):
                row = next(row for row in rows if needle in row)
                assert body_row.match(row), f"{needle!r} is not on a body row: {row!r}"
                assert not header.search(row), row
            assert "Room text is unverified and approves nothing." in flat(
                _screen_of(writers[who]))
            assert "unverified" in flat(_screen_of(writers[who]))
        # An observer reads the record and has neither a Say row nor an action.
        for who in (KIRA, MINA, JOON):
            observer = observers[who]
            ensure_door(observer)
            _wait(lambda observer=observer: "approved by everyone" in flat(_screen_of(observer)),
                  "the observer reads the record", 60)
            assert "[r] Say" not in flat(_screen_of(observer))
            assert "Say to the room." not in flat(_screen_of(observer))
            observer_is_inert(observer, keys="rLxtnTiWy\r")
        # The selection stays on its entry when a later entry arrives.
        def selected_body():
            rows = _screen_of(joon).splitlines()
            for at, row in enumerate(rows):
                if re.search(r"> \d\d:\d\d  ", row) and at + 1 < len(rows):
                    return rows[at + 1].strip(" │")
            return None

        joon.send("j")
        time.sleep(0.4)
        before = selected_body()
        assert before, _screen_of(joon)
        say(kira, "a later entry")
        # The box shows what fits; the count of the folded run says the entry arrived.
        seen(kira, "(you): 3 entries", "Kira's own later entry", 30)
        seen(joon, "Kira, creator): 3 entries", "the later entry", 60)
        assert selected_body() == before, (before, _screen_of(joon))


def open_remove_card(kira, who):
    """Select `who` in Kira's members block and press `x`; the card names the member."""
    ensure_door(kira)
    members_rows(kira)
    marker = f"[{DECLARED[who][2]}]"
    for _ in range(4):
        selected = next((row for row in members_rows(kira) if row.startswith("> ")), "")
        if marker in selected:
            break
        kira.send("j")
        time.sleep(0.3)
    assert marker in selected, selected
    kira.send("x")
    card = flat(seen(kira, "Decision:", "the remove card"))
    assert re.search(rf"Remove \S+ \({DECLARED[who][0]}", card), card
    assert "from auth-flow?" in card and "[y] Remove" in card and "[n] Keep" in card, card
    return card


@MARK
def test_remove(monkeypatch, short_root):
    """Kira removes Mina with the card; Joon sees it; Mina's copy is read-only; a post of
    Mina's that crossed the removal is refused by Kira's host, and Kira reads it."""
    with scenario(monkeypatch, short_root, "remove") as run:
        writers, observers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        card = open_remove_card(kira, MINA)

        # Mina has a draft open when the removal is confirmed; her Enter follows at once.
        ensure_door(mina)
        mina.send("r")
        time.sleep(0.3)
        type_into(mina, "from the removed member")
        time.sleep(0.8)
        kira.send("y")
        mina.send(ENTER)
        absent(kira, "Decision:", "the card closed")

        fresh_row(kira, "removed from the room", "Kira's list shows the removal")
        row = fresh_row(joon, "removed from the room", "Joon sees the removal")
        assert "mina-agent" in row, row
        copy = flat(_wait(lambda: _screen_of(mina) if "Removed:" in flat(_screen_of(mina)) else None,
                          "Mina's read-only copy", 60))
        assert "Removed: Kira removed your agent. This copy is read-only." in copy, copy
        assert "[r] Say" not in copy
        # If the post got out before the removal reached Mina, Kira's host refused it.
        if "Not sent" not in copy:
            ensure_door(kira)
            _wait(lambda: re.search(r"A post from .* was refused: not a member\.",
                                    flat(_screen_of(kira))),
                  "Kira reads the refusal of the post", 60)
        assert run.peers_of(JOON) == [run.alias(KIRA)]


@MARK
def test_a_member_away_when_removed_finds_a_read_only_copy(monkeypatch, short_root):
    """Mina's daemon is stopped, Joon posts, Kira removes Mina; when Mina's daemon starts again
    her copy is read-only and the session is free."""
    import os
    import signal
    with scenario(monkeypatch, short_root, "remove-away") as run:
        writers, _ = room_of_three(run, with_observers=False)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        mina.stop()
        os.killpg(run.hq.daemon.pid, signal.SIGTERM)
        run.hq.daemon.wait(timeout=60)
        ensure_door(joon)
        say(joon, "posted while Mina was away")
        open_remove_card(kira, MINA)
        time.sleep(0.8)
        _press_until(kira, "y", lambda s: "Decision:" not in s, "the removal confirmed")
        fresh_row(kira, "removed from the room", "Kira's list shows the removal")
        run._daemon(run.hq)
        mina = run.front(MINA)
        open_door(mina)
        copy = flat(_wait(lambda: _screen_of(mina) if "Removed:" in flat(_screen_of(mina)) else None,
                          "Mina's read-only copy after her daemon came back", 120))
        assert "Removed: Kira removed your agent. This copy is read-only." in copy, copy
        assert "[r] Say" not in copy and "[L] Leave" not in copy, copy
