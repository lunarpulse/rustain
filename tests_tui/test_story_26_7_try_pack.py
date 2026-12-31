"""Story 26.7 slice 4d: `rustain try` through the real front door.

Everything here is the shipped binary: the launcher starts a closed relay and two isolated
rustains, each in a pseudo-terminal of its own; the witness opens the windows the command
names (`try --hq`, `try --srv`) in two more pseudo-terminals, as a person would, and reads what
the command says. The model replies are the pack's recorded ones; no provider, key or account
is involved.

This is a **one-host replay**. It is not the two-host, NAT or installed-units evidence, and its
times say nothing about how long first contact takes by hand (that is `try --mode live`).
"""
from __future__ import annotations

import os
import signal
import subprocess
import tempfile
import time
from pathlib import Path

import pexpect
import pytest

MARK = pytest.mark.p2p_binary


def _binary() -> Path:
    path = Path(os.environ["RUSTAIN_TUI_BINARY"]).resolve()
    assert path.is_file(), path
    assert "release" not in path.parts, "this witness needs a debug relay-server,p2p binary"
    return path


@pytest.fixture
def world():
    """A runtime root and a home of their own: nothing of the operator's is read or written."""
    with tempfile.TemporaryDirectory(prefix="r267-", dir=os.path.expanduser("~")) as directory:
        root = Path(directory)
        runtime = root / "run"
        runtime.mkdir(mode=0o700)
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(root / "home"),
            "XDG_RUNTIME_DIR": str(runtime),
            "RUSTAIN_DATA_DIR": str(root / "data"),
            "RUSTAIN_CONFIG_DIR": str(root / "config"),
            "TERM": "xterm-256color",
        }
        (root / "home").mkdir()
        yield root, runtime, env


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
    launcher = subprocess.Popen(
        [str(binary), "try", *args], env=env, stdin=slave,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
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


def _windows(binary, env, runtime):
    """Open the two windows the command names, each in a terminal of its own."""
    _wait(lambda: any(runtime.glob("rustain-try-*/m/hq.sock")), "the hq window's socket", 120)
    views = []
    for flag in ("--hq", "--srv"):
        _wait(lambda f=flag: any(runtime.glob(f"rustain-try-*/m/{f[2:]}.sock")), f"{flag} socket")
        views.append(pexpect.spawn(str(binary), ["try", flag], env=env, dimensions=(30, 130)))
    return views


@MARK
def test_a_scene_that_is_not_in_the_pack_is_refused_and_nothing_is_made(world):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--scene", "15"], env=env, text=True,
                          capture_output=True, stdin=subprocess.DEVNULL, timeout=60)
    assert done.returncode == 2
    assert done.stdout == ""
    assert done.stderr == "scene 15 is not in the pack. Nothing was started.\n"
    assert list(runtime.iterdir()) == []


@MARK
def test_a_run_with_no_terminal_and_one_with_descriptor_63_open_are_refused_and_make_nothing(world):
    root, runtime, env = world
    binary = _binary()
    done = subprocess.run([str(binary), "try", "--scene", "1"], env=env, text=True,
                          capture_output=True, stdin=subprocess.DEVNULL, timeout=60)
    assert done.returncode == 2 and "needs a terminal" in done.stderr, done
    assert list(runtime.iterdir()) == []
    # On a terminal, but with descriptor 63 open (`63<file`): refused before anything is made.
    shell = pexpect.spawn("/bin/bash", ["-c", f"exec 63</dev/null; exec {binary} try --scene 1"],
                          env=env, dimensions=(30, 130))
    shell.expect(pexpect.EOF, timeout=60)
    shell.close()
    said = " ".join(shell.before.decode(errors="replace").split())
    assert shell.exitstatus == 2 and "descriptor 63 is open" in said and "Nothing was started." in said
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(600)
def test_the_pair_scene_replays_with_both_windows_open_and_ends_clean(world):
    """AC1/AC4: `try --scene 1` plays scene 0 (the prerequisite, once) and scene 1 after it;
    both windows say REPLAY; the run says one line per scene, exits 0, and removes its
    directory."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "1")
    views = []
    try:
        views = _windows(binary, env, runtime)
        for view in views:
            view.expect("REPLAY", timeout=120)
        out, err = _finish(launcher, 480)
    finally:
        for view in views:
            view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode == 0, (out, err)
    lines = out.splitlines()
    held = [line for line in lines if line.startswith("scene ") and ": held" in line]
    assert [line.split(":")[0] for line in held] == ["scene 0 set-up", "scene 1 pair"], out
    assert not any("DID NOT HOLD" in line for line in lines)
    assert "not a setup benchmark" in out
    assert list(runtime.iterdir()) == [], "the run's directory was removed"


def _alive(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def _run_pids(runtime, launcher_pid):
    """Every process of this run: the launcher's descendants (the sandbox's own file helper
    included, which clears its environment) and those whose environment names a directory of
    the run."""
    found, parents = set(), {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat = (entry / "stat").read_text()
            parents[int(entry.name)] = int(stat.rsplit(")", 1)[1].split()[1])
            environment = (entry / "environ").read_bytes()
        except (OSError, IndexError, ValueError):
            continue
        if f"{runtime}/rustain-try-".encode() in environment:
            found.add(int(entry.name))
    below = {launcher_pid}
    while True:
        more = {pid for pid, parent in parents.items() if parent in below} - below
        if not more:
            break
        below |= more
    return found | below


@MARK
@pytest.mark.timeout(900)
def test_the_notice_scene_overlaps_a_real_local_worker_with_the_server_ask(world):
    """AC8: with no provider key, hq's writer launches a real worker; while its request is
    still held the recorded srv ask arrives, one hq screen shows the notice and the working
    worker together, the worker finishes, the jump and the reply work, and the draft is intact."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "4")
    views = []
    try:
        views = _windows(binary, env, runtime)
        out, err = _finish(launcher, 800)
    finally:
        for view in views:
            view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode == 0, (out, err)
    held = [line.split(":")[0] for line in out.splitlines()
            if line.startswith("scene ") and ": held" in line]
    assert held == ["scene 0 set-up", "scene 1 pair", "scene 2 ask", "scene 3 reply-and-steer",
                    "scene 4 notice"], out
    overlap = [line for line in out.splitlines() if line.startswith("overlap: ")]
    assert len(overlap) == 1 and "Needs you (1)" in overlap[0] and "Agents 1/1" in overlap[0], out
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(900)
@pytest.mark.parametrize("sig", [signal.SIGINT, signal.SIGHUP], ids=["ctrl-c", "hangup"])
def test_a_run_stopped_while_the_worker_works_leaves_no_process_and_no_directory(world, sig):
    """AC9: a signal while hq's worker is still working ends the run; nothing of the run, the
    worker or any process a tool could have started survives, and the directory is gone."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "4")
    views = []
    try:
        views = _windows(binary, env, runtime)
        # The worker is working when hq's strip counts one running agent.
        views[0].expect("Agents 1/1", timeout=600)
        alive = _run_pids(runtime, launcher.pid)
        assert alive, "the run's processes were not found"
        launcher.send_signal(sig)
        out, err = _finish(launcher, 120)
    finally:
        for view in views:
            view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode not in (0, None), (out, err)
    assert "scene 4 notice: DID NOT HOLD" in out or "interrupted" in out or "terminated" in out \
        or "went away" in out, out
    _wait(lambda: not any(_alive(pid) for pid in alive), "the run's processes to be gone", 30)
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(2000)
def test_every_scene_replays_in_order_and_the_run_ends_clean(world):
    """AC1/AC5: `rustain try` plays scenes 0 to 8, one line each, exit 0."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env)
    views = []
    try:
        views = _windows(binary, env, runtime)
        out, err = _finish(launcher, 1800)
    finally:
        for view in views:
            view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode == 0, f"{out}\n{err}"
    held = [line.split(":")[0] for line in out.splitlines()
            if line.startswith("scene ") and ": held" in line]
    assert held == ["scene 0 set-up", "scene 1 pair", "scene 2 ask", "scene 3 reply-and-steer",
                    "scene 4 notice", "scene 5 watch", "scene 6 take-the-wheel",
                    "scene 7 stranger", "scene 8 end-access"], out
    assert "queued yes, admitted yes, answered yes" in out
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(300)
@pytest.mark.parametrize("sig", [signal.SIGINT, signal.SIGHUP], ids=["ctrl-c", "hangup"])
def test_an_interrupted_run_ends_clean_and_does_not_hold(world, sig):
    """Ctrl-C and a hangup stop the children, say the run ended early, exit non-zero and leave
    nothing of the run behind."""
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "1")
    try:
        _wait(lambda: any(runtime.glob("rustain-try-*/m/hq.sock")), "the run to be up", 120)
        launcher.send_signal(sig)
        out, err = _finish(launcher, 60)
    finally:
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode not in (0, None)
    assert list(runtime.iterdir()) == []


@MARK
@pytest.mark.timeout(300)
def test_a_killed_viewer_does_not_end_the_run(world):
    root, runtime, env = world
    binary = _binary()
    launcher = _start(binary, env, "--scene", "0")
    views = []
    try:
        views = _windows(binary, env, runtime)
        views[0].expect("REPLAY", timeout=120)
        views[0].kill(signal.SIGKILL)
        out, err = _finish(launcher, 240)
    finally:
        for view in views:
            view.close(force=True)
        if launcher.poll() is None:
            launcher.kill()
    assert launcher.returncode == 0, (out, err)
    assert "scene 0 set-up: held" in out


@MARK
def test_the_live_mode_prints_the_pages_and_measures_an_observers_record(world):
    root, runtime, env = world
    binary = _binary()
    record = ("action\t0\tsrv\tcommand\tworked\naction\t4\thq\tpaste\tworked\n"
              "asked\tt1/m1\nanswered\t90\tt1/m1\n")
    done = subprocess.run([str(binary), "try", "--mode", "live"], env=env, text=True,
                          input=record, capture_output=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert "starts nothing and spends nothing" in done.stdout
    assert "result:      met" in done.stdout
    assert list(runtime.iterdir()) == []


def _live(world, record, passes=True):
    root, runtime, env = world
    done = subprocess.run([str(_binary()), "try", "--mode", "live"], env=env, text=True,
                          input=record, capture_output=True, timeout=60)
    assert (done.returncode == 0) == passes, done.stdout + done.stderr
    return done.stdout


@MARK
def test_the_live_measure_counts_srv_three_and_hq_four_with_starts_and_queued_cards_apart(world):
    """D-172: srv at most 3 counted actions, hq at most 4, under 300 s from the first line;
    each side's first start and attach and every queued-card opening are reported apart."""
    met = ("action\t0\tsrv\tstart\tworked\naction\t1\tsrv\tattach\tworked\n"
           "action\t2\tsrv\tcommand\tworked\naction\t3\tsrv\tconsent\tworked\n"
           "action\t4\tsrv\tqueued\tworked\naction\t5\tsrv\tconfirmation\tworked\n"
           "action\t6\thq\tstart\tworked\naction\t7\thq\tattach\tworked\n"
           "action\t8\thq\tpaste\tworked\naction\t9\thq\tconsent\tworked\n"
           "action\t10\thq\tquestion\tworked\naction\t11\thq\tconfirmation\tworked\n"
           "asked\tt1/m1\nanswered\t299.9\tt1/m1\n")
    out = _live(world, met)
    assert "result:      met" in out, out
    for needed in ("srv actions: 3 (at most 3", "hq actions:  4 (at most 4",
                   "srv apart:    first start 1, first attach 1, queued cards opened 1",
                   "hq  apart:    first start 1, first attach 1, queued cards opened 0"):
        assert needed in out, out
    # srv's fourth counted action (a repeated start) is a miss that names srv's limit.
    out = _live(world, "action\t0\tsrv\tstart\tworked\n" + met, passes=False)
    assert "not met: srv needed 4 counted actions, and the limit is 3" in out, out
    # Exactly 300 s is a miss that names the time.
    out = _live(world, met.replace("299.9", "300"), passes=False)
    assert "not met: it took 300.0 s, starts included, and the limit is under 300 s" in out, out
