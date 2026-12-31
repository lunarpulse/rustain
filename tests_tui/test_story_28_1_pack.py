"""Story 28.1 slices 10a and 10b: `rustain try --room` through the real front door.

Everything here is the shipped binary and nothing else: the launcher starts a closed relay and one
isolated rustain per actor, each on a pseudo-terminal of its own, and plays the room scenes
(9: create the room; 15: the fourth instance, design, joins late). The witness opens the windows
the command names (`try --room`'s `--pane NAME`) in more pseudo-terminals, as a person would, and
reads what the command says. No provider key, no configuration of the operator's, no terminal
multiplexer: the run's own scenes turn each rustain's rooms on through its own card.

This is a **one-host replay**. The same playbook (`try --room --playbook`) is what a person
follows by hand on three machines.
"""
from __future__ import annotations

import os
import signal
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path

import pexpect
import pyte
import pytest

MARK = pytest.mark.p2p_binary
COLS = 130


def _binary() -> Path:
    path = Path(os.environ["RUSTAIN_TUI_BINARY"]).resolve()
    assert path.is_file(), path
    assert "release" not in path.parts, "this witness needs a debug relay-server,p2p binary"
    return path


SENTINEL_CONFIG = 'model = "sentinel-do-not-use"\n'


class Sentinel:
    """A listener standing where an operator's provider, proxy and daemon would be. The run
    must never reach it: its environment is its own."""

    def __init__(self):
        self.server = socket.socket()
        self.server.bind(("127.0.0.1", 0))
        self.server.listen(8)
        self.server.settimeout(0.2)
        self.hits = 0
        self.stopped = False
        self.thread = threading.Thread(target=self._accept, daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server.getsockname()[1]}"

    def _accept(self):
        while not self.stopped:
            try:
                connection, _ = self.server.accept()
            except (socket.timeout, OSError):
                continue
            self.hits += 1
            connection.close()

    def stop(self):
        self.stopped = True
        self.thread.join(2)
        self.server.close()


def owned_processes(runtime):
    """Every process whose command line or environment names this run's directory."""
    found = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        try:
            text = (entry / "cmdline").read_bytes() + (entry / "environ").read_bytes()
        except OSError:
            continue
        if str(runtime).encode() in text:
            found.append(entry.name)
    return found


@pytest.fixture
def world():
    """A runtime root and a home of their own. The operator's configuration, provider, key and
    proxy are sentinels: the run must neither read the one nor reach the others, and every
    process it made must be gone when it ends."""
    with tempfile.TemporaryDirectory(prefix="r281-", dir=os.path.expanduser("~")) as directory:
        root = Path(directory)
        runtime = root / "run"
        runtime.mkdir(mode=0o700)
        sentinel = Sentinel()
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(root / "home"),
            "XDG_RUNTIME_DIR": str(runtime),
            "RUSTAIN_DATA_DIR": str(root / "data"),
            "RUSTAIN_CONFIG_DIR": str(root / "config"),
            "TERM": "xterm-256color",
            "ANTHROPIC_BASE_URL": sentinel.url,
            "ANTHROPIC_API_KEY": "sentinel-key-do-not-use",
            "HTTPS_PROXY": sentinel.url,
            "HTTP_PROXY": sentinel.url,
            "ALL_PROXY": sentinel.url,
        }
        (root / "home").mkdir()
        (root / "config").mkdir()
        config = root / "config" / "config.toml"
        config.write_text(SENTINEL_CONFIG)
        before = (config.read_text(), config.stat().st_mtime_ns)
        try:
            yield root, runtime, env
        finally:
            sentinel.stop()
        assert sentinel.hits == 0, "the run reached the operator's provider or proxy"
        assert (config.read_text(), config.stat().st_mtime_ns) == before, \
            "the run touched the operator's configuration"
        assert owned_processes(runtime) == [], "a process of the run outlived it"


def _wait(predicate, what, timeout=120.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    raise AssertionError(f"timed out waiting for {what}")


def _start(binary, env, *args):
    """The launcher as a person starts it: on a terminal (its stdin), its output read here."""
    master, slave = os.openpty()
    try:
        launcher = subprocess.Popen(
            [str(binary), "try", "--room", *args], env=env, stdin=slave,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    except BaseException:
        os.close(master)
        raise
    finally:
        os.close(slave)
    launcher.terminal = master
    return launcher


def _finish(launcher, timeout):
    """The launcher's output once it ends; if it does not, what it had said by then."""
    try:
        return launcher.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        launcher.kill()
        out, err = launcher.communicate()
        pytest.fail(f"the launcher did not end in {timeout} s\n{out}\n{err}")


class Window:
    """One read-only window of the run. A thread feeds everything the window is shown to a
    terminal emulator and keeps each distinct screen it showed, squeezed to single spaces, so a
    wait is for a text that was on the screen at some moment, however brief."""

    def __init__(self, binary, env, runtime, name):
        _wait(lambda: any(runtime.glob(f"rustain-try-*/m/{name}.sock")), f"the {name} socket")
        self.name = name
        self.child = pexpect.spawn(str(binary), ["try", "--pane", name], env=env,
                                   dimensions=(30, COLS))
        self.screen = pyte.Screen(COLS, 30)
        self.stream = pyte.ByteStream(self.screen)
        self.frames = []
        self.stopped = False
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self._pump, daemon=True)
        self.thread.start()

    def _pump(self):
        while not self.stopped:
            try:
                data = self.child.read_nonblocking(65536, timeout=0.2)
            except pexpect.TIMEOUT:
                continue
            except (pexpect.EOF, OSError):
                return
            self.stream.feed(data)
            text = " ".join(" ".join(self.screen.display).replace("│", " ").split())
            with self.lock:
                if not self.frames or self.frames[-1] != text:
                    self.frames.append(text)

    def sees(self, text, timeout=240):
        """The window showed `text` at some moment (a sentence that wrapped still matches)."""
        wanted = " ".join(text.split())
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if any(wanted in frame for frame in self.frames):
                    return
            time.sleep(0.1)
        with self.lock:
            last = self.frames[-1] if self.frames else ""
        raise AssertionError(f"{self.name} never showed {text!r}; its last screen:\n{last}")

    def type(self, text):
        self.child.send(text)

    def close(self):
        self.stopped = True
        self.child.close(force=True)


def _windows(binary, env, runtime, names, into):
    """Open the windows, each registered in `into` as it starts, so that a failure on a later
    one still leaves the earlier ones to be closed."""
    for name in names:
        into[name] = Window(binary, env, runtime, name)
    return into


def _held(out):
    return [line.split(":")[0] for line in out.splitlines()
            if line.startswith("scene ") and ": held" in line]


def _close(windows, launcher):
    for window in windows.values():
        window.close()
    terminal = getattr(launcher, "terminal", None)
    if terminal is not None:
        os.close(terminal)
        launcher.terminal = None
    if launcher.poll() is None:
        launcher.kill()
        out, err = launcher.communicate()
        print(f"launcher said:\n{out}\n{err}")


@MARK
def test_a_scene_that_is_not_in_the_room_pack_is_refused_and_nothing_is_made(world):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--room", "--scene", "10"], env=env, text=True,
                          capture_output=True, stdin=subprocess.DEVNULL, timeout=60)
    assert done.returncode == 2
    assert done.stdout == ""
    assert done.stderr == "scene 10 is not in the pack. Nothing was started.\n"
    assert list(runtime.iterdir()) == []


@MARK
def test_a_room_run_with_no_terminal_is_refused_and_makes_nothing(world):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--room"], env=env, text=True,
                          capture_output=True, stdin=subprocess.DEVNULL, timeout=60)
    assert done.returncode == 2 and "needs a terminal" in done.stderr, done
    assert "--playbook" in done.stderr
    assert list(runtime.iterdir()) == []


@MARK
def test_the_playbook_still_prints_without_a_run_and_without_a_terminal(world):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--room", "--scene", "15", "--playbook"],
                          env=env, text=True, capture_output=True, stdin=subprocess.DEVNULL,
                          timeout=60)
    assert done.returncode == 0, done.stderr
    assert "Scene 9" in done.stdout and "Scene 15" in done.stdout
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(900)
def test_scene_9_creates_a_room_of_three_from_rooms_off_and_ends_clean(world):
    """E28-FR-25, scene 9: each fresh actor starts with rooms off and says so; the replay turns
    them on through each writer's own card, Kira creates `auth-flow`, Mina and Joon accept with
    their own limit, and every operator ends on three members. No key, no multiplexer, and
    nothing of the run is left behind."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "9")
    windows = {}
    try:
        _windows(binary, env, runtime, ["dev", "test", "docs", "console"], windows)
        for name in ("dev", "test", "docs"):
            windows[name].sees("REPLAY", 120)
        out, err = _finish(launcher, 600)
    finally:
        _close(windows, launcher)
    assert launcher.returncode == 0, "\n".join(line for line in (out + err).splitlines() if "scene " in line or "ended" in line)
    assert _held(out) == ["scene 9 create-room"], out
    assert "DID NOT HOLD" not in out
    assert "Replay run: model replies and spend are recorded" in out
    assert not any(runtime.glob("rustain-try-*")), "the run's directory was removed"
    assert "design" not in out, "the fourth instance belongs to scene 15"


@MARK
@pytest.mark.timeout(1500)
def test_the_whole_pack_adds_design_as_a_fourth_instance_in_a_second_window(world):
    """E28-FR-25, scene 15: design is not running at scene 9; its window opens when scene 15
    starts, Pearl turns rooms on, is invited, accepts, opens the room on the catch-up card,
    and Kira's room then shows four members."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env)
    windows = {}
    try:
        _windows(binary, env, runtime, ["dev", "test", "docs", "console"], windows)
        assert not any(runtime.glob("rustain-try-*/m/design.sock")), "design is not up yet"
        windows["design"] = Window(binary, env, runtime, "design")
        windows["design"].sees("REPLAY", 120)
        out, err = _finish(launcher, 900)
    finally:
        _close(windows, launcher)
    assert launcher.returncode == 0, "\n".join(line for line in (out + err).splitlines() if "scene " in line or "ended" in line)
    assert _held(out) == ["scene 9 create-room", "scene 15 late-join"], out
    assert "A new rustain joins now" in out
    assert not any(runtime.glob("rustain-try-*"))


@MARK
@pytest.mark.timeout(900)
def test_what_a_viewer_types_reaches_nobody_and_decides_nothing(world):
    """Every window is read-only: keys typed into the windows while the run waits, and again
    while it plays, do not reach any rustain. Had one turned a writer's rooms on, the scene's
    own wait for `Rooms are off.` would not hold."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "9")
    windows = {}
    typing = threading.Event()
    burst = "\x18ot" + "yyyynnnn" + "\r" + "\x18oiL" + " " + "\x1b"
    def keep_typing():
        while not typing.is_set():
            for window in list(windows.values()):
                try:
                    window.type(burst)
                except OSError:
                    pass
            time.sleep(0.15)
    typer = threading.Thread(target=keep_typing, daemon=True)
    try:
        _windows(binary, env, runtime, ["dev", "test", "docs"], windows)
        for window in windows.values():
            window.sees("REPLAY", 120)
        # From now until the run ends, every window is typed into as fast as a terminal takes it:
        # through the pairing, at every card, and at the confirmed joins. The scene holds only
        # if none of it reached a writer (rooms were on before `Rooms are off.`, an invite
        # answered, a room left).
        typer.start()
        out, err = _finish(launcher, 600)
    finally:
        typing.set()
        _close(windows, launcher)
    assert launcher.returncode == 0, "\n".join(line for line in (out + err).splitlines() if "scene " in line or "ended" in line)
    assert _held(out) == ["scene 9 create-room"], out


@MARK
@pytest.mark.timeout(300)
@pytest.mark.parametrize("sig", [signal.SIGINT, signal.SIGHUP], ids=["ctrl-c", "hangup"])
def test_an_interrupted_room_run_ends_clean_and_does_not_hold(world, sig):
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "9")
    try:
        _wait(lambda: any(runtime.glob("rustain-try-*/m/dev.sock")), "the run to be up", 120)
        launcher.send_signal(sig)
        out, err = _finish(launcher, 60)
    finally:
        _close({}, launcher)
    assert launcher.returncode not in (0, None)
    assert list(runtime.iterdir()) == []
