"""Story 26.4 slice S5: scenes 5 and 6 of the control-centre pack, through `rustain try`.

The shipped binary plays the pack on two real rustains (one pseudo-terminal each) over a closed
relay, with the pack's recorded model replies: no provider, key or account. The witness opens
the two windows the command names, as a person would, and reads what the command says.

Scene 5 (watch): srv's operator mints a view link in `/share`, hq pastes it; hq reads srv's
session (VIEW ONLY), is refused typing in words, sees one live answer, and the link ends when
srv revokes it. Scene 6 (take the wheel): a control link with no dialogs lets hq say something
and shows hq only a count while srv denies the write; a second control link with dialogs shows
hq the exact call, hq allows it once, srv's agent writes the note; `/clear` on srv ends the
reader.

This is a **one-host replay**: the two rustains share one account and one machine, and each
pane is 130x30. It is not the two-host or NAT run, and it does not witness the reader or the
decision card at 80x24 or 60x16 (`test_story_26_4_view.py`, `_control.py` and `_dialogs.py` do,
through the real front doors).

Run by hand (the `native_nightly` lane): `cd tests_tui && python -m pytest test_story_26_4_pack.py -q`
"""
from __future__ import annotations

import io
import re
import threading

import pexpect
import pyte
import pytest

from test_story_26_7_try_pack import (
    MARK, _binary, _finish, _start, _wait, world,  # noqa: F401
)

SCENES = ["scene 0 set-up", "scene 1 pair", "scene 2 ask", "scene 3 reply-and-steer",
          "scene 4 notice", "scene 5 watch", "scene 6 take-the-wheel"]
LINK_PREFIX = b"rustain://watch/v1."


class Window:
    """One window of the run, read as a person reads it: every distinct screen it painted, as
    text with the frame characters and line breaks squeezed to single spaces."""

    def __init__(self, view):
        self.view = view
        self.raw = io.BytesIO()
        self.screen = pyte.Screen(130, 30)
        self.stream = pyte.ByteStream(self.screen)
        self.frames = []
        threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self):
        while True:
            try:
                data = self.view.read_nonblocking(65536, timeout=1)
            except pexpect.TIMEOUT:
                continue
            except (pexpect.EOF, OSError):
                return
            self.raw.write(data)
            self.stream.feed(data)
            text = " ".join(" ".join(self.screen.display).replace("\u2502", " ").split())
            if not self.frames or self.frames[-1] != text:
                self.frames.append(text)

    def showed(self, words):
        return any(words in frame for frame in self.frames)


def _watching(binary, env, runtime):
    """The two windows the command names, each in a terminal of its own."""
    _wait(lambda: any(runtime.glob("rustain-try-*/m/hq.sock")), "the hq window's socket", 120)
    windows = {}
    for name in ("hq", "srv"):
        _wait(lambda n=name: any(runtime.glob(f"rustain-try-*/m/{n}.sock")), f"{name} socket")
        windows[name] = Window(
            pexpect.spawn(str(binary), ["try", f"--{name}"], env=env, dimensions=(30, 130)))
    return windows


@MARK
@pytest.mark.timeout(1500)
def test_scene_5_then_scene_6_replays_view_control_dialog_and_rotation(world):
    """Scene 6 plays its prerequisites once (0, 1, 2, 3, 5), every scene holds, and what the
    scenes claim is on the windows: hq's reader said VIEW ONLY and CONTROL, refused typing in
    words, read a count and then the exact call, and said its decision; srv said who decided;
    the link never reached hq's screen."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "6")
    windows = {}
    try:
        windows = _watching(binary, env, runtime)
        out, err = _finish(launcher, 1300)
    finally:
        for window in windows.values():
            window.view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode == 0, (out, err)
    lines = out.splitlines()
    held = [line.split(":")[0] for line in lines if line.startswith("scene ") and ": held" in line]
    assert held == SCENES, out
    assert not any("DID NOT HOLD" in line for line in lines), out
    assert list(runtime.iterdir()) == [], "the run's directory was removed"
    hq, srv = windows["hq"], windows["srv"]
    for words in ("VIEW ONLY", "CONTROL", "This link is view only: typing sends nothing.",
                  "Decisions wait on the host: 1 ordinary",
                  "dialog of the host's agent waits for your answer",
                  "The host's agent waits to run this exact call:",
                  "You allowed it once (control link).", "The note is written.",
                  "Ended: the host revoked this link.", "Ended: the watched session ended."):
        assert hq.showed(words), f"hq never showed {words!r}"
    assert hq.showed("tool Write ok"), "the reader never showed the write succeeding"
    # What the viewer typed on a view link reached nothing: not srv's screens or its model (every
    # model request matched the script, so none was made for it), and not hq's own draft.
    assert not srv.showed("hellohq") and not hq.showed("hellohq"), "view-only typing went somewhere"
    assert re.search(r"srv: (\d+) model turns asked for, \1 matched the script, 1 other", out), out
    assert srv.showed("link allowed Write once."), "srv was never told who decided"
    assert srv.showed("The note is written."), "srv's agent never wrote the note"
    # The link is srv's operator's alone: it was on srv's own door, and on no screen of hq's.
    assert LINK_PREFIX in srv.raw.getvalue(), "srv's own door never showed the link it minted"
    assert LINK_PREFIX not in hq.raw.getvalue(), "a guest link reached hq's screen"
    assert "rustain://watch" not in out + err, "a guest link reached the launcher's output"
