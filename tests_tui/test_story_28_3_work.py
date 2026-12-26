"""Story 28.3: what the operators of a room do about its work, on real screens.

The same three daemons and visible keys as the other room witnesses; nothing is injected into a
TUI. The operator's side: the Post item form (`p`), the Work block (`w`), releasing an item (`R`,
asked twice), the opener's answer to a mediator's proposal (`y` closes, `n` keeps the discussion
open), the notice a producer gets when a body is too large (and nobody else gets), and the
refusal of an agent's take of an item of another domain. A model's turn is scripted where an
agent has to act (take, propose, contribute); what the operators read is the real record.
"""
from __future__ import annotations

import hashlib
import re
import time

import harness
from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, _screen_of, _wait, ensure_door, flat, seen, short_root,
    type_into, absent,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_2_talk import room_of_three, scenario as talk_scenario
from test_story_28_3_requests import (
    ask, leave_door, model_rows, prompt, seed_artifact, text_turn, tool_turn,
    work_line, work_scene,
)

TAB = "\t"
BACKSPACE = "\x7f"
CTRL_X = "\x18"


def say_turn(expect: str, note: str):
    """A model's call of `room_say`: a proposal to close the discussion of the item the prompt
    names."""
    return {"expect": expect, "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 2},
            "content": [{"type": "tool_use", "name": "room_say", "input": {
                "kind": "proposal", "discussion": "{{item_label}}", "note": note}}]}


def post_item(tui, domain: str, title: str):
    """`p`, the domain replaced when it is not the first one, the title, Enter."""
    ensure_door(tui)
    tui.send("p")
    seen(tui, "Post item", "the item form", 30)
    if domain:
        tui.send(TAB)
        for _ in range(40):
            tui.send(BACKSPACE)
        type_into(tui, domain)
        tui.send(TAB)
    type_into(tui, title)
    time.sleep(0.4)
    tui.send(ENTER)
    seen(tui, title.split()[0], "the item in the Work lines", 60)


def label_of(tui, domain: str, what: str) -> str:
    """The label of the item of `domain`, from the folded Work line."""
    def found():
        match = re.search(r"(#[0-9a-f]{4,}) " + domain + " ", flat(_screen_of(tui)))
        return match.group(1) if match else None
    return _wait(found, what, 60)


@MARK
def test_post_items_with_the_form_and_every_member_reads_them(monkeypatch, short_root):
    """The creator posts three items with `p`; another member reads the same Work lines, with no
    Take key anywhere; a member who is neither creator nor mediator is told it cannot post."""
    with talk_scenario(monkeypatch, short_root, "work-form") as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        post_item(kira, "", "TITLE-A fix the parser")
        post_item(kira, "dev", "TITLE-B fix the lexer")
        post_item(kira, "test", "TITLE-C cover the cache")

        shown = work_line(joon, "test open", "the three items on Joon's screen")
        for domain in ("docs open", "dev open", "test open"):
            assert domain in shown, shown
        joon.send("w")
        opened = seen(joon, "WORK ITEMS", "the open Work block", 30)
        for title in ("TITLE-A fix the parser", "TITLE-B fix the lexer", "TITLE-C cover the cache"):
            assert f'"{title}"' in flat(opened), opened
        rail = flat("\n".join(row for row in opened.splitlines() if re.match(r"^\s*│\[", row)))
        assert "Take" not in rail and "[t]" not in rail, rail

        ensure_door(mina)
        mina.send("p")
        seen(mina, "Only the creator or the mediator posts items.", "the refusal for a member", 30)
        assert "Post item" not in flat(_screen_of(mina)).replace("[p] Post item", "")


@MARK
def test_release_asks_twice_and_the_item_is_open_again_for_everyone(monkeypatch, short_root):
    """Mina's agent takes an item; only its holder's operator is offered `R`; the first press
    asks, the second releases; the room reads the item open again, on every screen."""
    doc = work_scene({"hq": [
        tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
        text_turn("Took item", "Taken."),
    ]})
    with talk_scenario(monkeypatch, short_root, "work-release", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        post_item(kira, "dev", "TITLE-R release me")
        label = label_of(kira, "dev", "the item's label on Kira's screen")
        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        work_line(kira, f"{label} dev taken", "the take on Kira's screen")

        # Joon does not hold it: nothing to release.
        ensure_door(joon)
        joon.send("w")
        time.sleep(0.4)
        joon.send("R")
        seen(joon, "Nothing to release here.", "the answer to a member who holds nothing", 30)

        ensure_door(mina)
        mina.send("w")
        seen(mina, "taken by", "the Work block of the holder", 30)
        mina.send("R")
        asked = seen(mina, "Press R again to release it.", "the question", 30)
        assert f"Release {label}?" in flat(asked), asked
        time.sleep(1.5)
        mina.send("R")
        seen(mina, "Released. The item is open again", "the release", 30)
        work_line(kira, f"{label} dev open", "the item open again on Kira's screen")
        work_line(joon, f"{label} dev open", "the item open again on Joon's screen")


@MARK
def test_a_take_of_another_domain_is_refused_and_changes_nothing(monkeypatch, short_root):
    """Mina's agent (dev) tries to take an item of the test domain. Its host refuses in words
    the model reads back; no entry is written, so the item stays open on every screen."""
    doc = work_scene({"hq": [
        tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
        text_turn("That item is for another domain than your agent's.", "Tried."),
    ]})
    with talk_scenario(monkeypatch, short_root, "work-domain", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        post_item(kira, "test", "TITLE-W wrong domain")
        label = label_of(kira, "test", "the item's label")
        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        _wait(lambda: len(model_rows(run, "hq")) >= 2, "the model read the refusal", 90)
        time.sleep(3)
        for tui in (kira, mina, joon):
            shown = work_line(tui, f"{label} test open", "the item still open")
            assert "taken" not in shown, shown


@MARK
def test_proposal_to_close_an_item_discussion_is_kept_open_or_closed_by_the_opener(
        monkeypatch, short_root):
    """Kira's agent (the creator, so the mediator) proposes closing the discussion of an item
    she opened. Only her host raises the card; `n` keeps it open and the room reads it; a second
    proposal answered `y` is read as closed; the cards go once answered."""
    doc = work_scene({"srv": [
        say_turn("t283 propose one", "PROPOSAL-ONE close it"),
        text_turn("Posted to the room", "Filed one."),
        say_turn("t283 propose two", "PROPOSAL-TWO close it now"),
        text_turn("Posted to the room", "Filed two."),
    ]})
    with talk_scenario(monkeypatch, short_root, "work-proposal", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        post_item(kira, "dev", "TITLE-P discuss me")
        label = label_of(kira, "dev", "the item's label")

        ask(kira, f"t283 propose one {label}", "room_say", "the first proposal")
        # The card is counted, never focused; its notice is a toast that may be gone already.
        ensure_door(kira)  # the door's record is what raises the card
        seen(kira, "Needs you (1)", "the card on the opener's host", 90)
        for tui in (mina, joon):
            ensure_door(tui)
            seen(tui, "PROPOSAL-ONE close it", "the proposal in the record of another member", 90)
            assert "Needs you" not in flat(_screen_of(tui)), "a card on a host that did not open it"

        def answer(key: str):
            leave_door(kira)
            for _ in range(8):
                kira.send(CTRL_X)
                time.sleep(0.3)
                kira.send("q")
                time.sleep(1.5)
                if "Close discussion" in flat(_screen_of(kira)):
                    kira.send(ENTER)
                    break
                kira.send(ESC)
                time.sleep(0.4)
            seen(kira, "Decision: Close discussion", "the proposal card", 30)
            time.sleep(1.0)
            kira.send(key)

        answer("n")
        absent(kira, "Decision: Close discussion", "the card went", 30)
        ensure_door(mina)
        seen(mina, f"kept the discussion on item {label} open", "the answer in the record", 90)

        ask(kira, f"t283 propose two {label}", "room_say", "the second proposal")
        ensure_door(kira)
        seen(kira, "Needs you (1)", "the second card", 90)
        answer("y")
        absent(kira, "Decision: Close discussion", "the second card went", 30)
        ensure_door(joon)
        seen(joon, f"closed the discussion on item {label}", "the closing in the record", 90)
        ensure_door(joon)
        joon.send("w")  # the Work items sheet says it per item; the folded line does not
        shown = seen(joon, "discussion closed", "the item says its discussion is closed", 60)
        assert label in flat(shown), shown


@MARK
def test_a_body_too_large_is_told_to_its_producer_alone(monkeypatch, short_root):
    """Mina's agent hands in an artifact one byte over 16 MiB. Nothing is posted; Mina's
    operator reads the exact sentence with the size in it; no other screen does, and no
    contribution reaches the record."""
    big = b"x" * (16 * 1024 * 1024 + 1)
    doc = work_scene({"hq": [
        tool_turn("t283 take it", {"action": "take", "item": "{{item_label}}"}),
        text_turn("Took item", "Taken."),
        tool_turn("t283 contribute it", {
            "action": "contribute", "item": "{{item_label}}",
            "artifact": hashlib.sha256(big).hexdigest(),
            "summary": "SUMMARY-BIG", "product": "report"}),
        text_turn("larger than the 16 MB", "Refused."),
    ]})
    with talk_scenario(monkeypatch, short_root, "work-big", scene_doc=doc) as run:
        seed_artifact(run.world(MINA).ws, big)
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        post_item(kira, "dev", "TITLE-L too large")
        label = label_of(kira, "dev", "the item's label")
        ask(mina, f"t283 take it {label}", "room_work", "the take call")
        work_line(kira, f"{label} dev taken", "the take")
        # The card of a 17 MB call receives its exact input first; a debug build takes a while.
        ask(mina, f"t283 contribute it {label}", "room_work", "the contribute call", 600)
        # The toast clips the sentence at the screen's edge; the notification log holds it whole.
        seen(mina, "Not posted: the body is 17 MB and the room takes", "the producer's notice", 120)
        sentence = "Not posted: the body is 17 MB and the room takes up to 16 MB."
        mina.open_notification_log()
        assert sentence in flat(mina.read_notification_detail("Not posted")), "the whole sentence"
        mina.close_notification_log()
        _wait(lambda: len(model_rows(run, "hq")) >= 4, "the model was told", 60)
        time.sleep(3)
        for tui in (kira, joon):
            ensure_door(tui)
            time.sleep(1)
            screen = flat(_screen_of(tui))
            assert "Not posted: the body" not in screen, screen
            assert "contributed to" not in screen, screen
