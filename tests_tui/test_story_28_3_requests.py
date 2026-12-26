"""Story 28.3: the work of the room, done by real model turns through the real daemons.

Every action of the `room_work` tool (`post_item`, `take`, `contribute`, `read`) is called by a
scripted model of a real turn on a real daemon (the operator types the prompt into the
control-centre PTY; the scene provider answers with the tool call), and what each call did is
read where another member would read it: on another member's screen. The body of a
contribution is carried between two daemons over the relay and checked against its hash before
anything shows it.

The world: Kira (docs, creator), Mina (dev), Joon (test); three daemons over the loopback relay.
"""
from __future__ import annotations

import hashlib
import json
import re
import time
from pathlib import Path

import harness
from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, _screen_of, _wait, ensure_door, flat, seen,
    short_root,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_2_requests import named_say
from test_story_28_2_talk import room_of_three, scenario as talk_scenario

CTRL_X = "\x18"

OK_USAGE = {"input_tokens": 10, "output_tokens": 2}

TITLE = "TITLE-283 make the parser faster"
BODY = ("REPORT-BODY-283 all 14 cases pass; the parser is 3x faster.\n" * 40).encode()
SUMMARY = "SUMMARY-283 the benchmark report"


def tool_turn(expect, input_):
    return {"expect": expect, "stop_reason": "tool_use", "usage": OK_USAGE,
            "content": [{"type": "tool_use", "name": "room_work", "input": input_}]}


def text_turn(expect, text):
    return {"expect": expect, "stop_reason": "end_turn", "usage": OK_USAGE,
            "content": [{"type": "text", "text": text}]}


def work_scene(personas, needles=None):
    doc = {"scene": "28-3", "personas": {
        "srv": {"turns": []}, "hq": {"turns": []}, "hq2": {"turns": []},
        **{name: {"turns": turns} for name, turns in personas.items()}}}
    if needles:
        doc["request_observations"] = {"needles": needles}
    return doc


def artifact_id() -> str:
    return hashlib.sha256(BODY).hexdigest()


def seed_artifact(workspace: Path, body: bytes = BODY) -> str:
    """A report artifact in the world's own store, as a spoke of its agent would have left it."""
    ident = hashlib.sha256(body).hexdigest()
    directory = workspace / ".rustain" / "artifacts" / ident
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "body").write_bytes(body)
    (directory / "meta.json").write_text(json.dumps({
        "id": ident, "kind": "evidence", "producer": "agent-283", "content_hash": ident,
        "authority": [0] * 32, "provenance": [], "depends_on": [], "review": None,
        "host": {"host_id": "host-283", "workspace_id": "ws-283"}}))
    return ident


def model_rows(run, persona):
    return [row for row in run.stub.rows() if row.get("persona") == persona and row.get("turn")]


def leave_door(tui):
    """Escape until the room door is gone (a sheet inside it takes its own Esc first)."""
    for _ in range(5):
        if "Inspector:" not in flat(_screen_of(tui)):
            return
        tui.send(ESC)
        time.sleep(0.6)
    assert "Inspector:" not in flat(_screen_of(tui)), _screen_of(tui)


def prompt(tui, text: str):
    """The operator types a prompt for its own agent, with the room door closed."""
    leave_door(tui)
    harness.send_pty_command(tui, text)


def card_of(tui, tool: str, what: str, wait: float = 90) -> str:
    """The card of a model's call of `tool`, opened from the Needs-you list when it arrived
    counted and not focused."""
    try:
        seen(tui, f"Permission {tool}", f"the card of {what}", min(wait, 20))
    except AssertionError:
        # A card that arrives counted and not focused is opened from the Needs-you list.
        for _ in range(8):
            tui.send(CTRL_X)
            time.sleep(0.3)
            tui.send("q")
            time.sleep(1.5)
            if "Needs you ›" in flat(_screen_of(tui)):
                tui.send(ENTER)
                break
            tui.send(ESC)
            time.sleep(0.4)
        seen(tui, "Decision: Permission", f"the card of {what}", wait)
    return seen(tui, "[y] Allow", f"the rail of {what}", wait)


def allow(tui, tool: str, what: str, wait: float = 90):
    """The Elevated card of a model's call of `tool`: it names the tool, and one `y` allows that
    call once (after the card's inert interval)."""
    card_of(tui, tool, what, wait)
    time.sleep(1.0)
    tui.send("y")
    _wait(lambda: f"Permission {tool}" not in flat(_screen_of(tui)), f"{what} answered", 30)


def ask(tui, text: str, tool: str, what: str, wait: float = 90):
    """The operator's prompt, and the card of the call it makes, allowed."""
    prompt(tui, text)
    allow(tui, tool, what, wait)


def label_after(tui, prefix: str, pattern: str, what: str, timeout=60.0) -> str:
    def found():
        match = re.search(prefix + r"[^\n]*?(" + pattern + ")", flat(_screen_of(tui)))
        return match.group(1) if match else None
    return _wait(found, what, timeout)


def work_line(tui, needle: str, what: str, timeout=90.0) -> str:
    """The Work line of the room sheet, read from a fresh door each time until it says `needle`."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        ensure_door(tui)
        shown = flat(_screen_of(tui))
        if needle in shown:
            return shown
        leave_door(tui)
        time.sleep(2)
    raise AssertionError(f"{what}: {needle!r} never showed:\n{_screen_of(tui)}")


@MARK
def test_every_work_action_by_a_real_model_turn_reaches_the_other_members(monkeypatch, short_root):
    """Kira's model posts an item, Mina's takes it and contributes a report, and Kira's reads
    the body: each call is a real turn on a real daemon, and Joon's or Kira's screen shows it."""
    doc = work_scene({
        "srv": [
            tool_turn("t283 post it", {"action": "post_item", "domain": "dev", "title": TITLE}),
            text_turn("Posted item", "Posted."),
            tool_turn("t283 read it", {"action": "read", "contribution": "{{contribution_label}}"}),
            text_turn("REPORT-BODY-283", "Read."),
        ],
        "hq": [
            tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
            text_turn("Took item", "Taken."),
            tool_turn("t283 contribute it", {
                "action": "contribute", "item": "{{item_label}}", "artifact": artifact_id(),
                "summary": SUMMARY, "product": "report"}),
            text_turn("Contributed C", "Contributed."),
        ],
    }, needles={"body": "REPORT-BODY-283"})
    with talk_scenario(monkeypatch, short_root, "work-actions", scene_doc=doc) as run:
        seed_artifact(run.world(MINA).ws)
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]

        # post_item: Kira's model posts it; Joon, who did nothing, reads it in his room.
        ask(kira, "t283 post it", "room_work", "the post_item call")
        work_line(joon, "dev open", "the posted item on Joon's screen")
        label = label_after(joon, "Work", r"#[0-9a-f]{4,}", "the item's label on Joon's screen")
        leave_door(joon)

        # take: Mina's model takes it; Kira reads the holder.
        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        work_line(kira, f"{label} dev taken", "the take on Kira's screen")
        leave_door(kira)

        # contribute: Mina's model hands in the stored report; Joon's record names the marker.
        ask(mina, f"t283 contribute it {label}", "room_work", "the contribute call")
        ensure_door(joon)
        shown = seen(joon, f"contributed to {label} (report)", "the contribution on Joon's screen", 120)
        assert "not fetched" in flat(shown), shown
        assert SUMMARY in flat(shown), shown

        # The body crosses the relay from Mina's daemon to Joon's and is checked against its
        # hash before anything shows it.
        joon.send("j")
        time.sleep(0.5)
        for _ in range(12):
            if "[Enter] Fetch body" in flat(_screen_of(joon)):
                break
            joon.send("j")
            time.sleep(0.4)
        joon.send(ENTER)
        seen(joon, "Body matches its hash", "the fetched body on Joon's screen", 120)
        data = Path(run.world(JOON).env["RUSTAIN_DATA_DIR"])
        digests = {path.name for path in data.glob("shared-rooms/*/bodies/*")}
        assert hashlib.sha256(BODY).hexdigest() in digests, digests

        # read: Kira fetches too (so her host holds it), then her model reads it by its label.
        ensure_door(kira)
        seen(kira, f"contributed to {label} (report)", "the contribution on Kira's screen", 120)
        kira.send("j")
        for _ in range(12):
            if "[Enter] Fetch body" in flat(_screen_of(kira)):
                break
            kira.send("j")
            time.sleep(0.4)
        kira.send(ENTER)
        seen(kira, "Body matches its hash", "the fetched body on Kira's screen", 120)
        kira.send(ENTER)
        reader = seen(kira, "Contribution C", "the reader of the body", 30)
        code = re.search(r"Contribution (C[0-9a-f]{4,})", flat(reader))
        assert code, reader
        ask(kira, f"t283 read it {code.group(1)}", "room_work", "the read call")
        rows = _wait(lambda: len(model_rows(run, "srv")) >= 4 and model_rows(run, "srv"),
                     "Kira's model read the body", 90)
        needles = rows[3]["request_observations"]["needle_present"]
        assert needles["body"] is True, rows[3]
        assert not model_rows(run, "hq2"), "Joon's model was never asked"


BIG_BODY = (
    b"REPORT-HEAD-283 the start of a long report\n"
    + b"filler-283 a line that only makes the body long enough to be cut\n" * 700
    + b"REPORT-TAIL-283 the end that a model never reads whole\n"
)


@MARK
def test_read_tool_truncates_32k_and_the_turn_that_read_it_stays_tainted(monkeypatch, short_root):
    """Kira's model reads a body above 32 KiB: the answer is its first 32 KiB with the host's cut
    note, and the turn that read it holds what another member wrote. Kira grants Bash for good
    (`a` on its first card, and a control shows the grant is honoured on her own turns), yet the
    Bash call that follows the read, in that very turn and in a typed turn after it, waits for a
    card and nothing ran before it: a grant is for the operator's own text, not for a read body."""
    assert len(BIG_BODY) > 40 * 1024
    marker = short_root / "bash-ran"
    again = short_root / "bash-ran-later"
    doc = work_scene({
        "srv": [
            {"expect": "t283 control", "stop_reason": "tool_use", "usage": OK_USAGE,
             "content": [{"type": "tool_use", "name": "Bash",
                          "input": {"command": "echo CONTROL-283-OK"}}]},
            text_turn("CONTROL-283-OK", "Done."),
            {"expect": "t283 control again", "stop_reason": "tool_use", "usage": OK_USAGE,
             "content": [{"type": "tool_use", "name": "Bash",
                          "input": {"command": "echo CONTROL-283-TWO"}}]},
            text_turn("CONTROL-283-TWO", "Done again."),
            tool_turn("t283 post it", {"action": "post_item", "domain": "dev", "title": TITLE}),
            text_turn("Posted item", "Posted."),
            tool_turn("t283 read it", {"action": "read", "contribution": "{{contribution_label}}"}),
            {"expect": "cut at 32 KiB", "stop_reason": "tool_use", "usage": OK_USAGE,
             "content": [{"type": "tool_use", "name": "Bash",
                          "input": {"command": f"touch {marker}"}}]},
            text_turn("Permission denied by user", "Stopped."),
            {"expect": "t283 once more", "stop_reason": "tool_use", "usage": OK_USAGE,
             "content": [{"type": "tool_use", "name": "Bash",
                          "input": {"command": f"touch {again}"}}]},
        ],
        "hq": [
            tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
            text_turn("Took item", "Taken."),
            tool_turn("t283 contribute it", {
                "action": "contribute", "item": "{{item_label}}",
                "artifact": hashlib.sha256(BIG_BODY).hexdigest(),
                "summary": SUMMARY, "product": "report"}),
            text_turn("Contributed C", "Contributed."),
        ],
    }, needles={"head": "REPORT-HEAD-283", "tail": "REPORT-TAIL-283"})
    with talk_scenario(monkeypatch, short_root, "read-taint", scene_doc=doc) as run:
        seed_artifact(run.world(MINA).ws, BIG_BODY)
        writers = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]

        # Control: the operator grants Bash for good on the card of her own first call, and her
        # next typed call then runs with no card at all.
        prompt(kira, "t283 control")
        card_of(kira, "Bash", "the first Bash call", 60)
        time.sleep(1.0)
        kira.send("a")
        _wait(lambda: "Permission Bash" not in flat(_screen_of(kira)), "the grant given", 30)
        _wait(lambda: len(model_rows(run, "srv")) >= 2, "the first Bash call ran", 60)
        prompt(kira, "t283 control again")
        _wait(lambda: len(model_rows(run, "srv")) >= 4, "the granted Bash call ran unasked", 60)
        assert "Permission Bash" not in flat(_screen_of(kira)), _screen_of(kira)

        ask(kira, "t283 post it", "room_work", "the post_item call")
        work_line(kira, "dev open", "the posted item on Kira's screen")
        label = label_after(kira, "Work", r"#[0-9a-f]{4,}", "the item's label on Kira's screen")
        leave_door(kira)

        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        ask(mina, f"t283 contribute it {label}", "room_work", "the contribute call")
        ensure_door(kira)
        seen(kira, f"contributed to {label} (report)", "the contribution on Kira's screen", 120)
        kira.send("j")
        for _ in range(12):
            if "[Enter] Fetch body" in flat(_screen_of(kira)):
                break
            kira.send("j")
            time.sleep(0.4)
        kira.send(ENTER)
        seen(kira, "Body matches its hash", "the fetched body on Kira's screen", 120)
        kira.send(ENTER)
        reader = seen(kira, "Contribution C", "the reader of the body", 30)
        code = re.search(r"Contribution (C[0-9a-f]{4,})", flat(reader))
        assert code, reader

        # The read is allowed once; its answer is cut at 32 KiB and says so.
        ask(kira, f"t283 read it {code.group(1)}", "room_work", "the read call")
        rows = _wait(lambda: len(model_rows(run, "srv")) >= 8 and model_rows(run, "srv"),
                     "Kira's model was shown the read", 90)
        needles = rows[7]["request_observations"]["needle_present"]
        assert needles["head"] is True and needles["tail"] is False, rows[7]

        # The next call of the same turn is Bash, granted for good, and still asks.
        card = card_of(kira, "Bash", "the Bash call after the read", 60)
        assert "Bash" in flat(card), card
        time.sleep(3)
        assert not marker.exists(), "the tool ran before anyone answered"

        # The operator denies it and types another prompt: the body is still in the history
        # that request replays, so that turn is no more the operator's own text, and Bash asks
        # again.
        kira.send("n")
        _wait(lambda: "Permission Bash" not in flat(_screen_of(kira)), "the Bash card denied", 30)
        _wait(lambda: len(model_rows(run, "srv")) >= 9, "the denial reached the model", 60)
        prompt(kira, "t283 once more")
        card = card_of(kira, "Bash", "the Bash call of a later typed turn", 90)
        assert "Bash" in flat(card), card
        time.sleep(3)
        assert not again.exists(), "a later turn ran Bash on a body it replayed"


SHARED_BODY = (
    b"SHARED-HEAD-283 the start of a report the operator shows the agent\n"
    + b"filler-283 a line of the report that makes it longer than a message window\n" * 280
    + b"SHARED-TAIL-283 the end of the same report\n"
)


@MARK
def test_a_shared_body_rides_the_next_wake_request(monkeypatch, short_root):
    """Joon fetches Mina's 20 KiB report, reads it and presses `u`; when Kira then names his agent
    the request his model is given holds the whole body, inside the delimited block: a body
    above the 8 KiB window of messages is not dropped."""
    assert 16 * 1024 < len(SHARED_BODY) < 32 * 1024
    doc = work_scene({
        "srv": [
            tool_turn("t283 post it", {"action": "post_item", "domain": "dev", "title": TITLE}),
            text_turn("Posted item", "Posted."),
        ],
        "hq": [
            tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
            text_turn("Took item", "Taken."),
            tool_turn("t283 contribute it", {
                "action": "contribute", "item": "{{item_label}}",
                "artifact": hashlib.sha256(SHARED_BODY).hexdigest(),
                "summary": SUMMARY, "product": "report"}),
            text_turn("Contributed C", "Contributed."),
        ],
        "hq2": [text_turn("t283 what does the report say", "Read.")],
    }, needles={"head": "SHARED-HEAD-283", "tail": "SHARED-TAIL-283",
                "labelled": "body of contribution C", "block": "[room delivery "})
    with talk_scenario(monkeypatch, short_root, "share-rides", scene_doc=doc) as run:
        seed_artifact(run.world(MINA).ws, SHARED_BODY)
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]

        ask(kira, "t283 post it", "room_work", "the post_item call")
        work_line(joon, "dev open", "the posted item on Joon's screen")
        label = label_after(joon, "Work", r"#[0-9a-f]{4,}", "the item's label on Joon's screen")
        leave_door(joon)
        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        ask(mina, f"t283 contribute it {label}", "room_work", "the contribute call")

        ensure_door(joon)
        seen(joon, f"contributed to {label} (report)", "the contribution on Joon's screen", 120)
        joon.send("j")
        for _ in range(12):
            if "[Enter] Fetch body" in flat(_screen_of(joon)):
                break
            joon.send("j")
            time.sleep(0.4)
        joon.send(ENTER)
        seen(joon, "Body matches its hash", "the fetched body on Joon's screen", 120)
        joon.send(ENTER)
        seen(joon, "Contribution C", "the reader of the body", 30)
        joon.send("u")
        time.sleep(3)

        ensure_door(kira)
        named_say(kira, run.alias(JOON), "t283 what does the report say")
        asked = _wait(lambda: model_rows(run, "hq2"), "Joon's model asked", 90)
        needles = asked[0]["request_observations"]["needle_present"]
        assert needles["block"] and needles["labelled"], asked[0]
        assert needles["head"] is True and needles["tail"] is True, asked[0]
