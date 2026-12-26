"""Story 26.4 slice S1: the issuer's operator surface, through the real front doors.

Two fresh workspaces with a daemon each, paired through the real ceremony (the 26.3 scenario),
and the control centre's attached TUI in a PTY on the server. What is witnessed here:

* `/share` opens the share door at 80x24 and 60x16 and says what is true: sharing is off, and
  turning it on is the writer's act that edits the one `[sharing]` key of the user's config;
* with sharing on, this build offers no link yet (no role is active in S1), and a mint says so;
* a read-only attachment sees the door and its acting keys are refused: the config is unchanged;
* with sharing off, paired conversation behaves exactly as before (hq's message is admitted)
  and no `[sharing]` key or share file exists.

What these cases cannot show, and where it is proved instead: a peer or a read-only attachment
sending a raw share frame is refused in `daemon::server::share_surface::tests` and
`tests/p2p/share_door.rs`; link claims and the fence are in `share::issuer::tests`.

Run by hand (the `native_nightly` lane): `cd tests_tui && python -m pytest test_story_26_4_issuer.py -q`
"""
from __future__ import annotations

import re
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from test_story_26_2_pairing import MARK, _binary, _evidence, _press_until, _screen_of, _wait, short_root  # noqa: F401
from test_story_26_3_conversation import (
    ConversationScenario, _answer_cards, _cli_send, _says, _text_turn, _typed,
)


def _config(world) -> str:
    path = world.env["RUSTAIN_CONFIG_DIR"] + "/config.toml"
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def _sharing_key(world):
    found = re.search(r"^\[sharing\][^\[]*?enabled\s*=\s*(true|false)", _config(world),
                      re.MULTILINE | re.DOTALL)
    return found.group(1) if found else None


def _open_door(tui):
    _typed(tui, "/share")
    # The first Enter may only close the command completion: press until the door is up.
    return _press_until(tui, "\r", lambda screen: "Sharing is" in " ".join(screen.split()),
                        "the share door")


@MARK
@pytest.mark.timeout(420)
@pytest.mark.parametrize("width,height", [(80, 24), (60, 16)], ids=["80x24", "60x16"])
def test_the_share_door_turns_sharing_on_and_off_and_offers_no_link_yet(
        monkeypatch, short_root, width, height):
    binary = _binary()
    evidence = _evidence(f"26-4-issuer-door-{width}x{height}-")
    ConversationScenario.turns = {}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        run.pair()
        assert _sharing_key(run.srv) is None, "nothing says sharing before anyone asked"
        tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        screen = _open_door(tui)
        (evidence / "door.off.screen.txt").write_text(screen)
        flat = " ".join(screen.split())
        assert "Sharing is off." in flat, flat
        assert "Turn on" in flat, flat

        tui.send("t")
        on = _says(tui, "Sharing is on.", "sharing turned on", 45)
        (evidence / "door.on.screen.txt").write_text(on)
        assert "This host offers no link yet." in " ".join(on.split())
        _wait(lambda: _sharing_key(run.srv) == "true", "the setting written", 30)

        # No role is active in this build: a mint is refused in words, and nothing is minted.
        tui.send("v")
        _says(tui, "does not offer view links yet", "the mint refused in words", 30)
        assert "No link yet." in " ".join(_screen_of(tui).split())
        assert _sharing_key(run.srv) == "true"

        tui.send("T")
        _says(tui, "Sharing is off.", "sharing turned off", 45)
        _wait(lambda: _sharing_key(run.srv) == "false", "the setting cleared", 30)
        tui.send("\x1b")
        time.sleep(0.5)
        assert "Share" not in _screen_of(tui).splitlines()[0]


@MARK
@pytest.mark.timeout(420)
def test_a_read_only_attachment_sees_the_door_and_cannot_change_anything(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-issuer-readonly-")
    ConversationScenario.turns = {}
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        writer = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        mirror = run.front(run.srv, True, "srv-mirror")  # the writer slot is taken: read-only
        time.sleep(1.0)
        _typed(mirror, "/share")
        _press_until(mirror, "\r", lambda screen: "Share" in screen.splitlines()[0]
                     or "┌ Share" in screen, "the share door")
        screen = _says(mirror, "Read-only", "the door says it is read-only", 30)
        (evidence / "mirror.door.screen.txt").write_text(screen)
        mirror.send("t")
        time.sleep(1.5)
        after = _screen_of(mirror)
        (evidence / "mirror.after-t.screen.txt").write_text(after)
        assert "Sharing is on." not in " ".join(after.split()), after
        assert _sharing_key(run.srv) is None, "a read-only client changed the setting"
        assert writer is not None


@MARK
@pytest.mark.timeout(420)
def test_with_sharing_off_paired_conversation_is_unchanged_and_leaves_no_share_state(
        monkeypatch, short_root):
    binary = _binary()
    evidence = _evidence("26-4-issuer-off-")
    ConversationScenario.turns = {"srv": [_text_turn("a note from hq", "Got it.")]}
    monkeypatch.setattr(ConversationScenario, "agents_allowed", True)
    with ConversationScenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        run.pair()
        srv_tui = run.front(run.srv, True, "srv-writer")
        time.sleep(1.0)
        asked, last = [], {}
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(_cli_send, run.hq, run.alias(run.srv), "a note from hq", wait="40")
            _wait(lambda: (_answer_cards(evidence, asked, last, "srv", srv_tui), pending.done())[1],
                  "hq's CLI finishing", 120)
            sent = pending.result()
        text = sent.stdout + sent.stderr
        (evidence / "hq.send.txt").write_text(text)
        assert "admitted" in text, text
        _says(srv_tui, "Got it.", "srv's agent answering", 90)
        assert _sharing_key(run.srv) is None
        assert "[sharing]" not in _config(run.srv)
