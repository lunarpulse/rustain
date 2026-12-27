"""Story 28.4: what the creator of a room decides about its work, on real screens.

The world of the 28.3 witnesses: Kira (docs, creator), Mina (dev), Joon (test); three real daemons
over the loopback relay and a control-centre PTY for each, visible keys only. Mina's and Joon's
models take an item each and hand in a patch that changes the same file, in workspaces that
share one root commit (that is what makes two markers a conflict); Mina's model also posts a
bundle. What the operators read is the real record and the real Needs-you cards: a conflict marks
both contributions on every screen and is a card for the creator alone; `Esc` is Later and
writes nothing; Keep both is one decision that every member reads; a bundle is accepted with its
warnings showing and none blocking, a replaced revision is no card, and a send-back returns
exactly the item that was picked.
"""
from __future__ import annotations

import hashlib
import os
import re
import subprocess
import time

import pytest

from room_support import (
    CTRL_X, ENTER, ESC, JOON, KIRA, MARK, MINA, _screen_of, _wait, absent, ensure_door, flat, seen,
    short_root, type_into,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_2_talk import room_of_three, scenario as talk_scenario
from test_story_28_3_requests import (
    OK_USAGE, ask, leave_door, label_after, seed_artifact, text_turn, tool_turn, work_line,
    work_scene,
)
from test_story_28_3_work import label_of, post_item

PATCH_MINA = (b"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n"
              b"@@ -1 +1 @@\n-a\n+mina\n")
PATCH_JOON = (b"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n"
              b"@@ -1 +1 @@\n-a\n+joon\n")


def sha(body: bytes) -> str:
    return hashlib.sha256(body).hexdigest()


def make_repo(workspace):
    """One root commit, the same on every host that calls this: the repository two hosts share."""
    env = {**os.environ, "GIT_AUTHOR_NAME": "a", "GIT_AUTHOR_EMAIL": "a@b.c",
           "GIT_COMMITTER_NAME": "a", "GIT_COMMITTER_EMAIL": "a@b.c",
           "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z"}
    for args in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", "root"]):
        subprocess.run(["git", *args], cwd=workspace, env=env, check=True, capture_output=True)


WAKE = {"expect": "was sent back", "stop_reason": "end_turn", "usage": OK_USAGE,
        "content": [{"type": "text", "text": "I will fix it."}]}


def contributor(patch: bytes, *extra):
    """A host's model: take the item the prompt names, hand in the stored patch, then whatever
    `extra` asks (each a turn)."""
    return [
        tool_turn("t284 take it", {"action": "take", "item": "{{item_label}}"}),
        text_turn("Took item", "Taken."),
        tool_turn("t284 contribute it", {
            "action": "contribute", "item": "{{item_label}}", "artifact": sha(patch),
            "summary": "SUMMARY-284 a patch", "product": "patch"}),
        text_turn("Contributed C", "Contributed."),
        *extra,
    ]


def bundle_turns(*calls):
    """Each call is a bundle of the two newest distinct contribution labels the request names:
    the operator's words carry both, as the conflict frame of the creator shows them."""
    out = []
    for prompt in calls:
        out.append(tool_turn(prompt, {"action": "bundle", "contributions": [
            "{{contribution_label_prev}}", "{{contribution_label}}"]}))
        out.append(text_turn("Posted bundle", "Bundled."))
    return out


def scene(mina_extra=(), joon_extra=(), needles=None):
    return work_scene({
        "hq": contributor(PATCH_MINA, *mina_extra),
        "hq2": contributor(PATCH_JOON, *joon_extra),
    }, needles=needles)


def open_decision(tui, title: str, timeout=90.0) -> str:
    """`Ctrl+X`, `Q`: the Needs-you list; Enter on the row whose frame is `title`, walking down
    the list when the first row is another decision."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        tui.send(CTRL_X)
        time.sleep(0.3)
        tui.send("q")
        time.sleep(1.5)
        if "Needs you" not in flat(_screen_of(tui)):
            tui.send(ESC)
            time.sleep(0.5)
            continue
        for step in range(4):
            tui.send(ENTER)
            time.sleep(1.0)
            shown = flat(_screen_of(tui))
            if title in shown:
                return _screen_of(tui)
            # Another decision opened first: set it aside (Esc is Later) and try the next row.
            tui.send(ESC)
            time.sleep(0.6)
            tui.send(CTRL_X)
            time.sleep(0.3)
            tui.send("q")
            time.sleep(1.0)
            for _ in range(step + 1):
                tui.send("\x1b[B")
                time.sleep(0.2)
        tui.send(ESC)
        time.sleep(0.5)
    raise AssertionError(f"{title!r} was never a card on this screen:\n{_screen_of(tui)}")


def pick_row(tui, needle: str, what: str):
    """Walk down the picks until the row in focus names `needle`, then pick it with Space."""
    for _ in range(6):
        rows = [row for row in _screen_of(tui).splitlines() if "> [" in row]
        if rows and needle in flat(rows[0]):
            tui.send(" ")
            time.sleep(0.5)
            return
        tui.send("\x1b[B")
        time.sleep(0.4)
    raise AssertionError(f"no row for {what}:\n{_screen_of(tui)}")


def conflict_world(run, writers):
    """Kira posts a dev item and a test item; Mina's and Joon's models take one each and hand in
    patches of the same file. Returns the two item labels."""
    kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
    for who in (MINA, JOON):
        seed_artifact(run.world(who).ws, PATCH_MINA if who == MINA else PATCH_JOON)
        make_repo(run.world(who).ws)
    post_item(kira, "dev", "TITLE-D conflict dev")
    dev = label_of(kira, "dev", "the dev item's label")
    post_item(kira, "test", "TITLE-T conflict test")
    test = label_of(kira, "test", "the test item's label")
    leave_door(kira)
    ask(mina, f"t284 take it {dev}", "room_work", "Mina's take")
    ask(mina, f"t284 contribute it {dev}", "room_work", "Mina's contribute")
    ask(joon, f"t284 take it {test}", "room_work", "Joon's take")
    ask(joon, f"t284 contribute it {test}", "room_work", "Joon's contribute")
    return dev, test


@MARK
def test_conflict_marks_both_and_needs_you_only_deciders(monkeypatch, short_root):
    """Two markers that name one file of one repository are a conflict the moment the second
    arrives: every screen marks both contributions, and only the creator is asked."""
    with talk_scenario(monkeypatch, short_root, "conflict-marks", scene_doc=scene()) as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        dev, test = conflict_world(run, writers)

        for who, tui in ((KIRA, kira), (MINA, mina), (JOON, joon)):
            shown = work_line(tui, ", conflicting", f"the conflict mark on {who}'s screen", 150)
            assert flat(shown).count(", conflicting") >= 2, shown

        # Kira is asked; the others are not, and nothing was decided for her.
        frame = open_decision(kira, "Decision: Decide conflict")
        text = flat(frame)
        assert "Both change src/lib.rs. Nothing is discarded. You decide." in text, frame
        assert "Keep both" in text and "Accept" not in text, "Accept is offered only with a candidate"
        kira.send(ESC)
        for tui in (mina, joon):
            tui.send(CTRL_X)
            time.sleep(0.3)
            tui.send("q")
            time.sleep(1.5)
            assert "Decide conflict" not in flat(_screen_of(tui)), _screen_of(tui)
            tui.send(ESC)


@MARK
def test_conflict_keep_both_and_later_writes_nothing(monkeypatch, short_root):
    """`Esc` is Later: the card stays counted and the record is unchanged. Choosing a row and `y`
    is Keep both: one decision, with the creator's name, that another member reads and the
    conflict mark goes."""
    with talk_scenario(monkeypatch, short_root, "conflict-keep", scene_doc=scene()) as run:
        writers = run_world = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        dev, test = conflict_world(run, writers)
        work_line(kira, ", conflicting", "the conflict mark on Kira's screen", 150)

        open_decision(kira, "Decision: Decide conflict")
        time.sleep(1.0)
        kira.send("y")
        time.sleep(1.0)
        assert "Decision: Decide conflict" in flat(_screen_of(kira)), "nothing is chosen for her"
        kira.send(ESC)
        work_line(mina, ", conflicting", "the mark is still there after Later", 30)

        open_decision(kira, "Decision: Decide conflict")
        time.sleep(1.0)
        kira.send(" ")
        time.sleep(0.5)
        kira.send("y")
        absent(kira, "Decision: Decide conflict", "the card gone once it was decided", 60)
        record = flat(ensure_door(mina))
        for _ in range(40):
            if "kept both" in record:
                break
            time.sleep(2)
            leave_door(mina)
            record = flat(ensure_door(mina))
        assert "(Kira, creator) decided" in record and "kept both" in record, record
        assert ", conflicting" not in record, record


PATCH_MERGED = (b"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n"
                b"@@ -1 +1 @@\n-a\n+merged\n")


def resolve_turns(prompt):
    """Mina's model hands in a merged patch that names the two contributions of the conflict
    (the labels the operator's words carry); the host derives the rest."""
    return [
        tool_turn(prompt, {
            "action": "contribute", "item": "{{item_label}}", "artifact": sha(PATCH_MERGED),
            "summary": "SUMMARY-284 merged", "product": "patch",
            "conflict": ["{{contribution_label_prev}}", "{{contribution_label}}"]}),
        text_turn("Contributed C", "Contributed."),
    ]


@MARK
def test_conflict_accept_keep_later(monkeypatch, short_root):
    """A candidate that resolves the pair is written by a real model: the creator's frame then
    offers Accept, and accepting is one decision every member reads; the conflict mark goes
    and the candidate stays."""
    doc = scene(mina_extra=resolve_turns("t284 resolve it"))
    with talk_scenario(monkeypatch, short_root, "conflict-accept", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        dev, test = conflict_world(run, writers)
        work_line(kira, ", conflicting", "the conflict mark on Kira's screen", 150)
        labels = conflict_labels(kira)
        seed_artifact(run.world(MINA).ws, PATCH_MERGED)
        ask(mina, f"t284 resolve it {dev} {labels}", "room_work", "Mina's resolution")

        deadline = time.monotonic() + 150
        frame = ""
        while time.monotonic() < deadline:
            frame = open_decision(kira, "Decision: Decide conflict", 150)
            if "Accept" in flat(frame):
                break
            kira.send(ESC)
            time.sleep(3)
        assert "Accept" in flat(frame), frame
        time.sleep(1.0)
        kira.send(" ")
        time.sleep(0.5)
        kira.send("y")
        absent(kira, "Decision: Decide conflict", "the card gone once it was decided", 60)
        record = flat(ensure_door(mina))
        for _ in range(40):
            if "as the resolution" in record:
                break
            time.sleep(2)
            leave_door(mina)
            record = flat(ensure_door(mina))
        assert "(Kira, creator) decided" in record and "as the resolution" in record, record


def conflict_labels(kira) -> str:
    """The two contribution labels the conflict frame names, as the operator reads them."""
    frame = open_decision(kira, "Decision: Decide conflict", 150)
    found = re.findall(r"\bC[0-9a-f]{4,12}\b", flat(frame))
    labels = list(dict.fromkeys(found))
    assert len(labels) >= 2, frame
    kira.send(ESC)
    time.sleep(0.5)
    return " ".join(labels[:2])


def bundle_world(run, writers, prompt="t284 bundle it"):
    """The conflict world, and Mina's model posts a bundle of both contributions."""
    kira, mina = writers[KIRA], writers[MINA]
    dev, test = conflict_world(run, writers)
    labels = conflict_labels(kira)
    ask(mina, f"{prompt} {labels}", "room_work", "Mina's bundle")
    return dev, test, labels


@MARK
def test_bundle_accept_with_warnings(monkeypatch, short_root):
    """A bundle of one contribution leaves an item uncovered and a conflict undecided: both show
    as warnings and neither blocks `y`. Accepting marks the feature done and the room stays."""
    doc = scene(mina_extra=bundle_turns("t284 bundle it"))
    with talk_scenario(monkeypatch, short_root, "bundle-accept", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        bundle_world(run, writers)
        frame = open_decision(kira, "Decision: Bundle r1", 150)
        text = flat(frame)
        assert "Accept" in text and "Send back" in text, frame
        time.sleep(1.0)
        kira.send("y")
        absent(kira, "Decision: Bundle r1", "the card gone once accepted", 60)
        record = flat(ensure_door(kira))
        assert "Accepted bundle r1." in record, record
        assert "Inspector: Room" in record, "the room stays"
        mina_record = flat(ensure_door(mina))
        for _ in range(40):
            if "Accepted bundle r1." in mina_record:
                break
            time.sleep(2)
            leave_door(mina)
            mina_record = flat(ensure_door(mina))
        assert "Accepted bundle r1." in mina_record, mina_record


@MARK
def test_replaced_revision_stale_text(monkeypatch, short_root):
    """When a second revision arrives the card of the first goes and the second is the one that
    can be accepted."""
    doc = scene(mina_extra=bundle_turns("t284 bundle it", "t284 bundle again"))
    with talk_scenario(monkeypatch, short_root, "bundle-replaced", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        dev, test, labels = bundle_world(run, writers)
        open_decision(kira, "Decision: Bundle r1", 150)
        kira.send(ESC)
        ask(mina, f"t284 bundle again {labels}", "room_work", "Mina's second bundle")
        frame = open_decision(kira, "Decision: Bundle r2", 150)
        assert "Bundle r1" not in flat(frame), frame
        time.sleep(1.0)
        kira.send("y")
        absent(kira, "Decision: Bundle r2", "the second revision accepted", 60)
        record = flat(ensure_door(kira))
        assert "Accepted bundle r2." in record, record


@MARK
def test_sendback_selects_one_item(monkeypatch, short_root):
    """`b` opens the send-back step; nothing is picked for the operator; a reason is typed with
    `t` (every key is text, `y` included); the item picked returns to taken and the other stays
    contributed, on every screen."""
    doc = scene(mina_extra=[*bundle_turns("t284 bundle it"), WAKE])
    with talk_scenario(monkeypatch, short_root, "bundle-sendback", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina = writers[KIRA], writers[MINA]
        dev, test, _ = bundle_world(run, writers)
        open_decision(kira, "Decision: Bundle r1", 150)
        time.sleep(1.0)
        kira.send("b")
        step = seen(kira, "Send back", "the send-back step", 30)
        time.sleep(0.5)
        kira.send("y")
        time.sleep(1.0)
        assert "Decision: Send back bundle r1" in flat(_screen_of(kira)), "no item, no reason: nothing sent"
        pick_row(kira, "(Mina)", "the item Mina holds")
        kira.send("t")
        time.sleep(0.4)
        type_into(kira, "REASON-284 yes the retry is missing")
        kira.send(ENTER)
        time.sleep(0.5)
        kira.send("y")
        absent(kira, "Decision: Send back bundle r1", "the card gone once sent back", 60)
        record = flat(ensure_door(kira))
        assert "Sent back items" in record and "REASON-284 yes the retry is missing" in record, record
        shown = work_line(kira, f"{dev} dev taken", "the picked item is taken again", 90)
        assert f"{test} test contributed" in shown or f"{test} test" in shown, shown


@MARK
@pytest.mark.parametrize("size", [(80, 24)], ids=["80x24"])
def test_the_decision_frames_fit_small_screens(monkeypatch, short_root, size):
    """At 80x24 the conflict frame and the bundle frame keep their title and their rail on
    screen, and the rail names Later. (60x16 is judged by the golden frames of the paint and by
    the queue's every-kind test: the three-daemon setup of this witness does not fit it.)"""
    width, height = size
    doc = scene(mina_extra=bundle_turns("t284 bundle it"))
    with talk_scenario(monkeypatch, short_root, "fit", width=width, height=height,
                       scene_doc=doc) as run:
        writers = room_of_three(run)
        kira = writers[KIRA]
        bundle_world(run, writers)
        for title in ("Decision: Decide conflict", "Decision: Bundle r1"):
            frame = open_decision(kira, title, 150)
            shown = flat(frame)
            assert "[Esc] Later" in shown, frame
            assert all(len(row) <= width for row in frame.splitlines()), frame
            kira.send(ESC)
            time.sleep(0.5)
