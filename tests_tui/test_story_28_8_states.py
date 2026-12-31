"""Story 28.8 unit A8: `rustain try --room --states`, through the real front door.

The panel lists the four states of a room that outlives its creator; the key pressed on the
launcher's terminal starts the same room as scene 9 leaves it (Kira, Mina and Joon in
`auth-flow`) and then does what the state is, on the shipped binary alone: real writer
terminals, a closed relay, no provider key. Recorded replies only: these states ask no model.

What each state shows is each pane's own words, which the run itself waits for on the pane's
screen; the witness reads the run's own verdict per state, and that the windows open as the
command says.

The creator's machine stops in states 1 and 2, so those wait for the product's own probe
(every 30 s, two failed sends): minutes of real time, not a sleep.
"""
from __future__ import annotations

import os
import signal
import subprocess

import pexpect
import pytest

from test_story_28_1_pack import (  # noqa: F401  (`world` is a fixture)
    MARK, _binary, _close, _finish, _held, _windows, world,
)

def _launch(binary, env):
    """`try --room --states` as a person starts it: on a terminal, which they press a key on."""
    master, slave = os.openpty()
    try:
        launcher = subprocess.Popen(
            [str(binary), "try", "--room", "--states"], env=env, stdin=slave,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    except BaseException:
        os.close(master)
        raise
    finally:
        os.close(slave)
    launcher.terminal = master
    return launcher


def _run_state(world, key, expected):
    root, runtime, env = world
    binary = _binary()
    launcher = _launch(binary, env)
    windows = {}
    try:
        os.write(launcher.terminal, key.encode())
        _windows(binary, env, runtime, ["dev", "test", "docs", "console"], windows)
        for name in ("dev", "test", "docs"):
            windows[name].sees("REPLAY", 120)
        out, err = _finish(launcher, 900)
    finally:
        _close(windows, launcher)
    assert launcher.returncode == 0, "\n".join(
        line for line in (out + err).splitlines() if line.startswith("scene ") or "ended" in line)
    assert _held(out) == ["scene 9 create-room", expected], out
    assert "DID NOT HOLD" not in out
    assert "design" not in out
    assert not any(runtime.glob("rustain-try-*")), "the run's directory was removed"
    return out


@MARK
def test_the_panel_names_the_four_states_and_q_starts_nothing(world):
    root, runtime, env = world
    launcher = _launch(_binary(), env)
    try:
        os.write(launcher.terminal, b"q")
        out, err = _finish(launcher, 60)
    finally:
        _close({}, launcher)
    assert launcher.returncode == 0, (out, err)
    for line in ("[1] Creator offline, a co-operator acting", "[2] Unattended",
                 "[3] Successor", "[4] Archive", "REPLAY: recorded replies",
                 "The panel only starts a state and judges nothing", "Nothing was started."):
        assert line in out, out
    assert list(runtime.iterdir()) == []


@MARK
def test_without_a_terminal_the_states_are_refused_and_nothing_is_made(world):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--room", "--states"], env=env, text=True,
                          capture_output=True, stdin=subprocess.DEVNULL, timeout=60)
    assert done.returncode == 2 and "needs a terminal" in done.stderr, done
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(1200)
def test_state_4_archive_is_read_only_on_every_pane(world):
    _run_state(world, "4", "scene 24 state-archive")


@MARK
@pytest.mark.timeout(1200)
def test_state_3_successor_is_the_creator_on_the_panes_that_are_up(world):
    _run_state(world, "3", "scene 23 state-successor")


@MARK
@pytest.mark.timeout(1500)
def test_state_1_a_co_operator_acts_for_the_room_when_the_creator_is_away(world):
    _run_state(world, "1", "scene 21 state-acting")


@MARK
@pytest.mark.timeout(1500)
def test_state_2_the_room_is_unattended_when_the_creator_and_the_co_operator_are_away(world):
    _run_state(world, "2", "scene 22 state-unattended")


def _chooser():
    """The launcher at its prompt, on a terminal pexpect can read the modes of."""
    env = {k: v for k, v in os.environ.items() if k in ("PATH", "HOME", "TERM")}
    child = pexpect.spawn(str(_binary()), ["try", "--room", "--states"], env=env,
                          dimensions=(30, 130), encoding="utf-8")
    child.expect("Press 1 to 4", timeout=60)
    return child


@MARK
@pytest.mark.parametrize("how", ["ctrl-c", "sigterm", "sighup"])
def test_interrupting_the_chooser_puts_the_terminals_echo_back(how):
    """At the prompt the terminal has no echo and no line; however the prompt is left, the
    terminal is the one the person had."""
    child = _chooser()
    try:
        assert child.getecho() is False, "the chooser should be reading single keys"
        if how == "ctrl-c":
            child.send("\x03")
        else:
            child.kill(signal.SIGTERM if how == "sigterm" else signal.SIGHUP)
        child.expect(pexpect.EOF, timeout=30)
        assert child.getecho() is True, "the terminal was left without echo"
        child.close()
        if how == "ctrl-c":
            assert child.exitstatus == 0
    finally:
        child.close(force=True)
