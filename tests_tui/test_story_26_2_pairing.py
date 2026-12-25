"""Story 26.2 slice 5: one-exchange pairing through the real front doors.

Everything here is the shipped binary: `rustain relay pair-local` (the local-only,
unprivileged ceremony: a registrar, a socket publisher and a relay under one fresh
CA, in one OS account), two fresh workspaces with a daemon each, `rustain pair` on
the server side in a PTY, and the control centre's TUI in a PTY (an attached writer
and a standalone one, at 80x24 and 60x16). Only the provider boot probes are
stubbed. Nothing is injected into TuiState; the link travels as a bracketed paste.

This is a **one-host** witness. It is not the two-machine, NAT or installed-units
evidence (those stay gaps), and its action counts and times are one-host
measurements with a scripted operator, never the owner's <5-minute target.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import pexpect
import pytest

import harness
from decision_frame_helpers import decision_frame
from fixtures.scene_provider import SceneStub
from harness import StructuralTUI, stop_process_group

# The link: prefix, issuer(64 hex) . ceremony(32 hex) . secret(64 hex) . origin(base64url).
LINK = re.compile(r"rustain-pair-v1\.[0-9a-f]{64}\.[0-9a-f]{32}\.([0-9a-f]{64})\.[A-Za-z0-9_-]+")
PRESS = "\x1b[200~{}\x1b[201~"
WORDS_ROW = re.compile(r"│\s{3,}([a-z]+)  ([a-z]+)  ([a-z]+)\s{3,}│")


class World:
    """One fresh agent workspace: own data dir, own HOME, own config."""

    def __init__(self, root: Path, name: str, stub: SceneStub, evidence: Path, joined: Path):
        self.name = name
        self.ws = root / name
        self.config = self.ws / ".rustain"
        self.config.mkdir(parents=True)
        (self.ws / ".env").write_text("")
        self.home = root / (name + "-home")
        self.home.mkdir()
        self.evidence = evidence
        self.joined = joined
        self.env = {
            **os.environ,
            **stub.env(name, self.home),
            "TERM": "xterm-256color",
            "RUSTAIN_CONFIG_DIR": str(self.config),
            "RUSTAIN_DATA_DIR": harness.protected_data_dir(self.ws / ".rustain_data"),
            "RUSTAIN_LOG_PATH": str(evidence / (name + ".runtime.log")),
            "RUST_LOG": "debug",
        }
        # An empty config.toml in the operator directory, outside the workspace.
        self.env["RUSTAIN_CONFIG_DIR"] = harness.operator_config_copy(self.config)
        (Path(self.env["RUSTAIN_CONFIG_DIR"]) / "config.toml").touch()

    def run(self, args, **kw):
        return subprocess.run([str(self.joined), *args], cwd=self.ws, env=self.env,
                              capture_output=True, text=True, timeout=30, **kw)

    def endpoint_id(self) -> str:
        # Before any run exists: the plain binary, no local flags.
        out = subprocess.run([self.env["S262_BIN"], "pair", "--id"], cwd=self.ws, env=self.env,
                             capture_output=True, text=True, timeout=30)
        assert out.returncode == 0, out.stdout + out.stderr
        value = out.stdout.strip()
        assert re.fullmatch(r"[0-9a-f]{64}", value), value
        return value

    def roster(self) -> dict:
        path = self.config / "p2p.json"
        return json.loads(path.read_text()) if path.exists() else {}


def _joined_wrapper(directory: Path, binary: Path) -> Path:
    """A launcher that gives the process a read-only descriptor of the run's public
    CA and the two local flags, exactly as the banner instructs participants."""
    script = directory / "rustain-joined"
    script.write_text(
        "#!/bin/bash\n"
        'exec 9<"$S262_CA"\n'
        'exec "$S262_BIN" --pair-local-run "$S262_RUN" --pair-local-ca-fd 9 "$@"\n'
    )
    script.chmod(0o755)
    return script


class Run:
    """`rustain relay pair-local`: the supervisor of the local ceremony."""

    def __init__(self, binary: Path, directory: Path, issuer: str, evidence: Path):
        self.dir = directory / "run"
        self.proc = subprocess.Popen(
            [str(binary), "relay", "pair-local", "--run-dir", str(self.dir), "--issuer", issuer],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)
        banner = ""
        deadline = time.monotonic() + 60
        while "Ctrl-C" not in banner:
            assert time.monotonic() < deadline, banner
            line = self.proc.stdout.readline()
            assert line, banner
            banner += line
        (evidence / "pair-local-banner.txt").write_text(banner.replace(str(self.dir), "<run-dir>"))
        self.registrar = re.search(r"registrar\s+(https://127\.0\.0\.1:\d+)", banner).group(1)
        self.relay = re.search(r"relay\s+(https://127\.0\.0\.1:\d+/)", banner).group(1)
        self.ca = self.dir / "ca.pem"

    def roster(self) -> dict:
        path = self.dir / "workspace" / ".rustain" / "p2p.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def stop(self):
        stop_process_group(self.proc)


def _wait(predicate, what, timeout=45.0):
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value:
            return value
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.05)


def _screen_of(tui: StructuralTUI) -> str:
    return tui.get_screen_text()


def _frame(tui, width, height, rail):
    return decision_frame(_screen_of(tui), "Pair", rail, width=width, height=height,
                          crumb_title=None)


class Scenario:
    """The whole local ceremony, with the evidence it leaves."""

    def __init__(self, binary: Path, evidence: Path, root: Path, monkeypatch, width: int, height: int,
                 scene: dict | None = None):
        # `scene`: the provider scene the worlds talk to; by default no persona has a turn.
        self.scene_doc = scene
        self.binary, self.evidence, self.root = binary, evidence, root
        self.width, self.height = width, height
        monkeypatch.setattr(harness, "TERM_COLS", width)
        monkeypatch.setattr(harness, "TERM_ROWS", height)
        self.stack = ExitStack()
        self.seen_secret: set[str] = set()

    def __enter__(self):
        evidence, root = self.evidence, self.root
        scene = evidence / "scene.json"
        scene.write_text(json.dumps(self.scene_doc or {"scene": "26-2", "personas": {
            "srv": {"turns": []}, "hq": {"turns": []}}}) + "\n")
        self.stub = self.stack.enter_context(SceneStub(scene, evidence / "requests.jsonl"))
        self.joined = _joined_wrapper(evidence, self.binary)
        # Worlds first: the server's endpoint ID is what the run delegates.
        self.srv = World(root, "srv", self.stub, evidence, self.joined)
        self.hq = World(root, "hq", self.stub, evidence, self.joined)
        self.hq2 = World(root, "hq2", self.stub, evidence, self.joined)  # a second presenter, no daemon
        for world in (self.srv, self.hq, self.hq2):
            world.env["S262_BIN"] = str(self.binary)
        self.srv_id = self.srv.endpoint_id()
        self.hq_id = self.hq.endpoint_id()
        self.run = Run(self.binary, root, self.srv_id, evidence)
        self.stack.callback(self.run.stop)
        for world in (self.srv, self.hq, self.hq2):
            world.env.update({"S262_CA": str(self.run.ca), "S262_RUN": str(self.run.dir)})
        (self.srv.config / "relay.json").write_text(
            json.dumps({"mode": "configured", "relays": [self.run.relay]}) + "\n")
        self.srv.env["RUSTAIN_CONFIG_DIR"] = harness.operator_config_copy(self.srv.config)
        for world in (self.srv, self.hq):
            self._daemon(world)
        return self

    def __exit__(self, *exc):
        self.stack.close()

    def _daemon(self, world: World):
        log = self.stack.enter_context((self.evidence / (world.name + ".daemon.log")).open("w"))
        process = subprocess.Popen(
            [str(world.joined), "daemon", "start", "--foreground"], cwd=world.ws, env=world.env,
            stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        self.stack.callback(stop_process_group, process)

        def up():
            assert process.poll() is None, (self.evidence / (world.name + ".daemon.log")).read_text()
            status = subprocess.run([str(world.joined), "daemon", "status"], cwd=world.ws,
                                    env=world.env, capture_output=True, text=True, timeout=10)
            return status.returncode == 0 and "running" in (status.stdout + status.stderr).lower()

        _wait(up, world.name + " daemon", 60)
        world.daemon = process

    # ── the two front doors ────────────────────────────────────────────

    def server_cli(self):
        log = self.stack.enter_context((self.evidence / "srv.pair.terminal.txt").open("w"))
        child = pexpect.spawn(str(self.srv.joined), ["pair"], cwd=str(self.srv.ws),
                              env=self.srv.env, encoding="utf-8", timeout=60,
                              dimensions=(self.height, self.width))
        child.delaybeforesend = 0
        child.logfile_read = log
        self.stack.callback(child.close, force=True)
        return child

    def hq_tui(self, attached: bool, observer: bool = False, world=None):
        world = world or self.hq
        args = []
        if attached:
            # A second attach finds the writer slot taken and is granted read-only.
            args = ["daemon", "attach"]
        name = world.name + ("-observer" if observer else "")
        tui = StructuralTUI(binary=world.joined, build=False, fresh=False, workspace=world.ws,
                            env_overrides=world.env, extra_args=args)
        tui.screens = self.stack.enter_context((self.evidence / (name + ".screens.jsonl")).open("w"))
        terminal = self.stack.enter_context((self.evidence / (name + ".terminal.txt")).open("w"))
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        tui.child.logfile_read = terminal
        return tui

    # ── helpers ────────────────────────────────────────────────────────

    def mint_link(self, child) -> str:
        child.expect(LINK)
        link = child.match.group(0)
        self.seen_secret.add(child.match.group(1))
        return link

    def words_of(self, tui) -> list[str]:
        screen = _wait(lambda: WORDS_ROW.search(_screen_of(tui)), "the words on hq's screen")
        return list(screen.groups())


def _srv_words(child) -> list[str]:
    child.expect(r"Words:\s+([a-z]+)  ([a-z]+)  ([a-z]+)")
    return [child.match.group(i) for i in (1, 2, 3)]


def _registrar_status(run, link: str) -> dict:
    """The registrar's own public status for the link's ceremony, over the run's TLS."""
    import http.client
    import ssl
    ceremony = link.split(".")[2]
    context = ssl.create_default_context(cafile=str(run.run.ca))
    host, port = run.run.registrar.removeprefix("https://").split(":")
    conn = http.client.HTTPSConnection(host, int(port), context=context, timeout=10)
    conn.request("POST", "/pair/v1/status", json.dumps({"ceremony": ceremony}),
                 {"Content-Type": "application/json"})
    reply = conn.getresponse()
    assert reply.status == 200, reply.status
    return json.loads(reply.read())


def _secrets_absent(scenario: Scenario, extra_roots=()):
    """`pair_paste_is_private`: neither the link nor its secret is on any surface of
    the control centre or its workspace, data, config, home and logs. (The server's own
    terminal is the one place the link is shown.)"""
    needles = [s.encode() for s in scenario.seen_secret]
    found = []
    for root in (scenario.hq.ws, scenario.hq.home, Path(scenario.hq.env["RUSTAIN_DATA_DIR"]),
                 Path(scenario.hq.env["RUSTAIN_CONFIG_DIR"]), *extra_roots):
        if not root.exists():
            continue
        for path in root.rglob("*"):
            try:
                if path.is_file() and not path.is_symlink() and path.stat().st_size < 64 * 1024 * 1024:
                    data = path.read_bytes()
                    if any(needle in data for needle in needles) or b"rustain-pair-v1." in data:
                        found.append(str(path))
            except OSError:
                continue
    for name in ("hq.runtime.log", "hq.daemon.log", "hq.screens.jsonl", "hq.terminal.txt"):
        path = scenario.evidence / name
        if path.exists():
            data = path.read_bytes()
            if any(needle in data for needle in needles) or b"rustain-pair-v1." in data:
                found.append(str(path))
    assert not found, f"the pair link reached: {found}"


HANDOFF = "pairing handed the ordinary route to the running transport"
# The one operator notice for an old record, in the daemon's log and on the issuer's terminal.
LEGACY = "without recording what this build needs to treat it as paired"
# What a probe, a ping or a route step logs when it had to stage a route itself, which the
# pairing's own handoff makes unnecessary.
ON_DEMAND = "the owner staged a route on demand"


def _sockets(pid: int) -> int:
    """How many distinct sockets the process holds: the independent observation that a
    daemon did or did not bring a peer transport up (a refused probe proves neither). It is
    compared against a proven pairing's daemon, never against a constant."""
    held = set()
    for fd in Path(f"/proc/{pid}/fd").iterdir():
        try:
            target = os.readlink(fd)
        except OSError:
            continue
        if target.startswith("socket:["):
            held.add(target)
    return len(held)


def _logged(scenario: Scenario, world: World, needle: str) -> bool:
    """Whether `needle` is in a world's daemon output or runtime log so far."""
    # The runtime log rolls by date (`<name>.runtime.log.<date>`).
    paths = [scenario.evidence / (world.name + ".daemon.log"),
             *scenario.evidence.glob(world.name + ".runtime.log*")]
    return any(path.exists() and needle in path.read_text(errors="replace") for path in paths)


def _binary() -> Path:
    path = Path(os.environ["RUSTAIN_TUI_BINARY"]).resolve()
    assert path.is_file(), path
    assert "release" not in path.parts, "this witness needs a debug relay-server,p2p binary"
    return path


def _evidence(prefix: str) -> Path:
    root = Path(os.environ.get("RUSTAIN_CAPTURE_EVIDENCE_DIR", tempfile.gettempdir())).resolve()
    root.mkdir(parents=True, exist_ok=True)
    return Path(tempfile.mkdtemp(prefix=prefix, dir=root))


@pytest.fixture
def short_root():
    # Short scratch paths keep the real AF_UNIX sockets below SUN_LEN.
    with tempfile.TemporaryDirectory(prefix="r262-", dir=os.path.expanduser("~")) as directory:
        yield Path(directory)


MARK = pytest.mark.p2p_binary


RAIL = ("[y] Words match", "[n] They differ", "[Esc] Later")


def _press_until(tui, key, predicate, what, timeout=20.0):
    """Press `key` like a person would, again until the frame takes it: a key inside
    the 500 ms window is dropped, never replayed, so it is simply pressed again."""
    deadline = time.monotonic() + timeout
    while True:
        tui.send(key)
        settle = time.monotonic() + 0.4
        while time.monotonic() < settle:
            screen = _screen_of(tui)
            if predicate(screen):
                return screen
            time.sleep(0.05)
        assert time.monotonic() < deadline, f"{what}\n{screen}"


def _strict_frame(tui, width, height, rail):
    screen = _screen_of(tui)
    got = decision_frame(screen, "Pair", rail, width=width, height=height,
                         crumb_title="Pair with a server agent")
    if got is None:
        got = decision_frame(screen, "Pair", rail, width=width, height=height,
                             crumb_title=None)
    return got


def _srv_press_until(child, answer, pattern, what, timeout=30.0):
    """The same for the server's terminal: a line typed inside the 500 ms window is
    dropped; type it again."""
    deadline = time.monotonic() + timeout
    while True:
        child.sendline(answer)
        try:
            child.expect(pattern, timeout=1.0)
            return
        except pexpect.TIMEOUT:
            assert time.monotonic() < deadline, what


@MARK
@pytest.mark.parametrize("attached,width,height",
                         [(True, 80, 24), (True, 60, 16), (False, 80, 24), (False, 60, 16)],
                         ids=["attached-80x24", "attached-60x16", "local-80x24", "local-60x16"])
def test_writer_pairs_with_the_server_in_one_exchange(monkeypatch, short_root, attached, width, height):
    binary = _binary()
    evidence = _evidence(f"26-2-{'attached' if attached else 'local'}-{width}x{height}-")
    with Scenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        started = time.monotonic()
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=attached)
        tui.send("a draft that must survive")
        assert "a draft that must survive" in _wait(
            lambda: _screen_of(tui) if "a draft that must survive" in _screen_of(tui) else None,
            "the draft in the composer")
        tui.send(PRESS.format(link))
        # Reading: the link is masked; nothing of it is on the screen.
        screen = _wait(lambda: _screen_of(tui) if "Decision: Pair" in _screen_of(tui) else None,
                       "the Pair frame")
        assert not LINK.search(screen) and "rustain-pair-" not in screen
        words = run.words_of(tui)
        srv_words = _srv_words(srv)
        assert words == srv_words, (words, srv_words)
        (evidence / "hq.words.screen.txt").write_text(_screen_of(tui))
        frame = _wait(lambda: _strict_frame(tui, width, height, RAIL), "the Pair frame, whole")
        (evidence / "hq.words.frame.txt").write_text("\n".join(frame))
        # An early `y`: sent as soon as the words are seen on a frame (inside the 500 ms that
        # start at their paint). It is dropped, never replayed: the registrar, observed over
        # the real TLS route until the window has surely passed (measured from the frame we
        # saw, not slept), never receives a vote from hq, and the screen never says
        # "You confirmed".
        painted = time.monotonic()
        tui.send("y")
        while time.monotonic() - painted < 0.9:
            early = _registrar_status(run, link)
            assert early["voted"] == [False, False], f"the early y was counted: {early}"
            time.sleep(0.15)  # pacing the registrar's pre-auth budget, not evidence
        assert "You confirmed" not in _screen_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen,
                     "the waiting state after y")
        waiting = _wait(lambda: _screen_of(tui) if "[y] Words match" not in _screen_of(tui) else None,
                        "the rail after y")
        (evidence / "hq.waiting.screen.txt").write_text(waiting)
        assert "[n] They differ" in waiting and "[Esc] Later" in waiting
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        srv.expect(pexpect.EOF, timeout=30)
        srv.close()
        assert srv.exitstatus == 0, (srv.exitstatus, srv.signalstatus)
        final = _wait(lambda: _screen_of(tui) if "Decision: Pair" not in _screen_of(tui)
                      and "Paired with" in " ".join(_screen_of(tui).split()) else None,
                      "the pair receipt on hq", 60)
        done = time.monotonic() - started
        (evidence / "hq.receipt.screen.txt").write_text(final)
        # The composer and its draft stayed where they were; no frame is open.
        assert "a draft that must survive" in final
        # Both sides' operator rosters are untouched: a pairing is the pairing journal's, and
        # no ceremony writes `p2p.json`. The effective list (checked below) names the other.
        srv_roster, hq_roster = run.srv.roster(), run.hq.roster()
        assert srv_roster.get("agents", {}) == {}, srv_roster
        assert hq_roster.get("agents", {}) == {}, hq_roster
        # R3-262-01: each running daemon took the pairing's ordinary route in the
        # pairing's own handoff, before anything below (a probe, a ping, a restart, a
        # route step) could have staged one.
        for world in (run.srv, run.hq):
            _wait(lambda world=world: _logged(run, world, HANDOFF),
                  f"the pairing's handoff in {world.name}'s daemon")
        # R3-262-01 / W1: the first ordinary exchange each side takes is the peer's own
        # probe (srv probes hq first, with hq having run no command at all; then hq probes
        # srv, which has only *sent* one), over the ordinary route the pairing's handoff
        # installed. The receiver answered it on the attributed, relay-carried ordinary
        # path; and (asserted below) neither owner ever had to stage a route on demand, so
        # the relay ownership was continuous from the proof lease through the handoff.
        # (A `peer ping` needs the receiver's ingress, which `listen` unset does not run.)
        for world, other in ((run.srv, run.hq_id), (run.hq, run.srv_id)):
            probe = world.run(["peer", "probe", f"agent-{other[:8]}"])
            (evidence / (world.name + ".probe.txt")).write_text(probe.stdout + probe.stderr)
            assert probe.returncode == 0, probe.stdout + probe.stderr
            assert "is reachable" in probe.stdout and "relay" in probe.stdout, probe.stdout
            listed = world.run(["peer", "list", "--json"])
            (evidence / (world.name + ".peer-list.json")).write_text(listed.stdout)
            # AC1: the effective list names the other, labelled as a pairing's, although the
            # operator roster is unchanged.
            effective = {row["alias"]: row for row in json.loads(listed.stdout)["peers"]}
            row = effective[f"agent-{other[:8]}"]
            assert row["source"] == "pairing" and row["pinned"] is True, effective
        relay_agents = run.run.roster().get("agents", {})
        assert len(relay_agents) == 2, relay_agents
        # Nothing above ever had to stage a route: the handoff installed it, continuously.
        for world in (run.srv, run.hq):
            assert not _logged(run, world, ON_DEMAND), (
                f"{world.name}'s owner staged a route on demand: the handoff did not install it")
        _secrets_absent(run)
        (evidence / "measure.txt").write_text(
            "ONE-HOST MEASUREMENT (scripted operator; not the owner's two-machine target)\n"
            f"srv operator actions: 2 (run `rustain pair`, press y)\n"
            f"hq operator actions before the first question: 2 (paste, press y); the third (ask) "
            f"is not taken here: the composer still holds the draft and focus\n"
            f"wall time, `rustain pair` start to both receipts: {done:.1f} s\n")


@MARK
def test_observer_cannot_vote_and_later_resumes_with_the_draft_intact(monkeypatch, short_root):
    """AC5: an observer sees one bit and its keys decide nothing; Esc is Later and the
    pairing resumes (with the draft) when the writer reopens it; the server never
    sees an `y` from the observer."""
    width, height = 80, 24
    binary = _binary()
    evidence = _evidence("26-2-observer-")
    with Scenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        writer = run.hq_tui(attached=True)
        observer = run.hq_tui(attached=True, observer=True)
        assert "attached" in _screen_of(observer)
        writer.send("draft kept")
        _wait(lambda: "draft kept" in _screen_of(writer), "the draft")
        writer.send(PRESS.format(link))
        run.words_of(writer)
        _wait(lambda: "1 pairing waiting for the writer" in _screen_of(observer),
              "the observer's one bit")
        assert "agent-" not in _screen_of(observer), "the observer learns no name or words"
        observer.send("y")
        observer.send("n")
        time.sleep(1.0)
        assert "You confirmed" not in _screen_of(writer) and "Cancellation" not in _screen_of(writer)
        # Later: Esc closes the frame, the pairing stays counted, the draft stays.
        time.sleep(0.6)
        writer.send("\x1b")
        screen = _wait(lambda: _screen_of(writer) if "Decision: Pair" not in _screen_of(writer) else None,
                       "the frame closed by Later")
        assert "draft kept" in screen and "Needs you (1)" in screen.replace("  ", " ") or "Needs you" in screen
        # Resume through /pair (reopens the same item), then answer.
        writer.send("\x18")
        writer.send("q")
        _wait(lambda: "Needs you" in _screen_of(writer), "the Needs-you list")
        writer.send("\r")
        _wait(lambda: "Decision: Pair" in _screen_of(writer), "the frame reopened")
        _press_until(writer, "y", lambda screen: "You confirmed. Waiting for" in screen, "y after resume")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(writer).split()), "the receipt", 60)
        _secrets_absent(run)


@MARK
def test_a_differing_word_cancels_for_both_and_trusts_nothing(monkeypatch, short_root):
    width, height = 80, 24
    binary = _binary()
    evidence = _evidence("26-2-decline-")
    with Scenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        run.words_of(tui)
        time.sleep(0.8)
        tui.send("n")
        _wait(lambda: "Pairing cancelled. Nothing was trusted and the link is used up." in
              " ".join(_screen_of(tui).split()), "the authoritative cancel", 40)
        srv.expect(r"did not confirm\. Nothing was trusted\.", timeout=40)
        assert run.hq.roster().get("agents", {}) == {} and run.srv.roster().get("agents", {}) == {}
        assert run.run.roster().get("agents", {}) == {}, "the relay admitted nobody"
        _secrets_absent(run)


@MARK
def test_revoke_makes_the_next_probe_on_the_warm_pair_refused(monkeypatch, short_root):
    """AC8 through the CLI front door: after `rustain peer revoke`, the peer's next
    probe over the warm connection is refused with the honest post-send copy."""
    width, height = 80, 24
    binary = _binary()
    evidence = _evidence("26-2-revoke-")
    with Scenario(binary, evidence, short_root, monkeypatch, width, height) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        run.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(tui).split()), "receipt", 60)
        hq_alias, srv_alias = f"agent-{run.srv_id[:8]}", f"agent-{run.hq_id[:8]}"
        warm = run.hq.run(["peer", "probe", hq_alias])
        assert "is reachable" in warm.stdout, warm.stdout
        revoked = run.srv.run(["peer", "revoke", srv_alias])
        (evidence / "srv.revoke.txt").write_text(revoked.stdout + revoked.stderr)
        assert revoked.returncode == 0, revoked.stdout + revoked.stderr
        refused = run.hq.run(["peer", "probe", hq_alias])
        (evidence / "hq.probe-after-revoke.txt").write_text(refused.stdout + refused.stderr)
        assert refused.returncode != 0
        assert "did not admit this frame. Nothing was delivered." in refused.stdout, refused.stdout


def _stop_daemon(world: World):
    stop_process_group(world.daemon)
    _wait(lambda: world.daemon.poll() is not None, world.name + " daemon exit", 30)


def _pin_of(key_hex: str) -> dict:
    """The roster entry that pins the Ed25519 key `key_hex` (64 hex characters)."""
    import base64
    x = base64.urlsafe_b64encode(bytes.fromhex(key_hex)).rstrip(b"=").decode()
    return {"pinnedKey": {"alg": "EdDSA", "x": x}}


def _rewrite(path: Path, edit):
    # A pairing never writes the operator roster, so the file may not exist yet.
    data = json.loads(path.read_text()) if path.exists() else {}
    edit(data)
    path.write_text(json.dumps(data) + "\n")


@MARK
def test_a_real_restart_finishes_a_proven_promotion_and_reports_old_state_truthfully(
        monkeypatch, short_root):
    """R3-262-08/09 through the shipped daemon: with `listen` unset, a restart after a
    crash that left only evidence-backed intent finishes it **before** deciding whether
    to listen, and the peer is then reachable (a qualified round trip). A record no
    evidence ever backed is told to the operator, binds nothing on its own, and is told
    again with `listen` on; once the peer is paired again the notice is gone."""
    binary = _binary()
    evidence = _evidence("26-2-restart-")
    with Scenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        run.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(tui).split()), "the receipt", 60)
        alias = f"agent-{run.srv_id[:8]}"
        ledger = run.hq.config / "p2p-pairing.json"
        reach = run.hq.config / "p2p-reach.json"

        # The process died between recording the proven intent and the pin and route.
        _stop_daemon(run.hq)

        def crash(data):
            for grant in data["grants"].values():
                assert grant["state"] == "Committed" and grant["proven"] is True, grant
                grant["state"] = "Committing"
        _rewrite(ledger, crash)
        _rewrite(reach, lambda data: data["peers"].pop(alias))
        assert run.hq.roster().get("agents", {}) == {}, "premise: a pairing never wrote the roster"
        assert "listen" not in run.hq.roster(), "premise: listen is unset"

        run._daemon(run.hq)
        _wait(lambda: alias in json.loads(reach.read_text()).get("peers", {})
              and all(grant["state"] == "Committed"
                      for grant in json.loads(ledger.read_text())["grants"].values()),
              "the restart finishing the proven promotion")
        assert run.hq.roster().get("agents", {}) == {}, "recovery wrote the operator roster"
        probe = run.hq.run(["peer", "probe", alias])
        (evidence / "hq.probe-after-restart.txt").write_text(probe.stdout + probe.stderr)
        assert probe.returncode == 0 and "is reachable" in probe.stdout, probe.stdout + probe.stderr
        assert not _logged(run, run.hq, LEGACY), "a proven pairing was reported as legacy"
        # The instrument's positive control: the daemon of a proven pairing holds this many.
        proven_sockets = _sockets(run.hq.daemon.pid)

        # A record that no evidence ever backed (an earlier build's): no implicit bind.
        _stop_daemon(run.hq)

        def unproven(data):
            for grant in data["grants"].values():
                grant["proven"] = False
        _rewrite(ledger, unproven)
        # The earlier build had also pinned the peer on the roster: that pin is the operator's
        # own now (it grants no pairing relay exception), and the notice says what it holds.
        _rewrite(run.hq.config / "p2p.json",
                 lambda data: data.setdefault("agents", {}).__setitem__(alias, _pin_of(run.srv_id)))
        run._daemon(run.hq)
        _wait(lambda: _logged(run, run.hq, LEGACY), "the legacy notice at start (listen unset)")
        assert "still pins that peer" in (run.evidence / "hq.daemon.log").read_text(errors="replace") \
            or _logged(run, run.hq, "still pins that peer"), "the notice names the pin it found"
        refused = run.hq.run(["peer", "probe", alias])
        (evidence / "hq.probe-legacy.txt").write_text(refused.stdout + refused.stderr)
        assert refused.returncode != 0 and "is reachable" not in refused.stdout, \
            refused.stdout + refused.stderr
        assert alias in run.hq.roster().get("agents", {}), "the operator's pin was not deleted"
        # An independent observation, not the refused probe: a daemon whose only record is
        # an unproven one with `listen` unset holds fewer sockets than a proven pairing's daemon, so no transport is bound.
        assert _sockets(run.hq.daemon.pid) < proven_sockets, (
            "an unproven record brought a transport up", _sockets(run.hq.daemon.pid), proven_sockets)

        # The same notice with `listen` explicitly on (the listener's own path).
        _stop_daemon(run.hq)
        _rewrite(run.hq.config / "p2p.json", lambda data: data.update({"listen": True}))
        # Fresh output only: the notice of the earlier start must not satisfy this one.
        for rolled in evidence.glob("hq.runtime.log*"):
            rolled.write_text("")
        run._daemon(run.hq)
        _wait(lambda: _logged(run, run.hq, LEGACY), "the legacy notice at start (listen on)")
        assert "still pins that peer" in (run.evidence / "hq.daemon.log").read_text(errors="replace") \
            or _logged(run, run.hq, "still pins that peer")

        # The notice states what the roster holds now: no pin, then another key, each in
        # the daemon (listen unset again) and nowhere does it claim all traffic is lost.
        other_key = _pin_of(run.hq_id)
        for label, edit, expected in (
                ("the pin is gone", lambda data: data["agents"].pop(alias),
                 "no pin for that peer is on this machine's roster"),
                ("the alias pins another key",
                 lambda data: data["agents"].__setitem__(alias, other_key),
                 "no longer pins that peer")):
            _stop_daemon(run.hq)
            _rewrite(run.hq.config / "p2p.json", lambda data: data.pop("listen", None))
            _rewrite(run.hq.config / "p2p.json", edit)
            for rolled in evidence.glob("hq.runtime.log*"):
                rolled.write_text("")
            run._daemon(run.hq)
            _wait(lambda: _logged(run, run.hq, LEGACY), f"the legacy notice ({label})")
            assert _logged(run, run.hq, expected), (label, expected)
            assert not _logged(run, run.hq, "still pins that peer"), label
            assert not _logged(run, run.hq, "no longer carries"), label
        _stop_daemon(run.hq)

        # The issuer's own terminal says the same, from the same snapshot: here the
        # server's record is the unproven one.
        _rewrite(run.srv.config / "p2p-pairing.json", unproven)
        issuer = run.server_cli()
        issuer.expect(re.escape("without recording what this build needs to treat it as paired"),
                      timeout=30)
        issuer.expect(re.escape("pairing-specific relay exception"), timeout=10)
        issuer.sendintr()


@MARK
def test_one_yes_alone_never_pairs_and_both_do(monkeypatch, short_root):
    """AC5/M3a: a single *yes* (even waited on) grants nothing; the matched positive
    control is the same ceremony completing when the server says yes too."""
    binary = _binary()
    evidence = _evidence("26-2-oneyes-")
    with Scenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        run.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        end = time.monotonic() + 8
        while time.monotonic() < end:
            assert "Both of you confirmed" not in " ".join(_screen_of(tui).split())
            time.sleep(0.2)
        status = _registrar_status(run, link)
        assert status["phase"] == "Comparing" and status["publication"] == "not_decided", status
        assert run.hq.roster().get("agents", {}) == {} and run.run.roster().get("agents", {}) == {}
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt (positive control)")
        _wait(lambda: "Paired with" in " ".join(_screen_of(tui).split()), "the receipt", 60)
        assert len(run.run.roster().get("agents", {})) == 2


@MARK
def test_a_used_link_starts_no_second_comparison(monkeypatch, short_root):
    """AC6/M1: a second presenter of an already-claimed link is refused and never sees
    words; the first pairing still completes (matched positive control)."""
    binary = _binary()
    evidence = _evidence("26-2-reuse-")
    with Scenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        srv = run.server_cli()
        link = run.mint_link(srv)
        first = run.hq_tui(attached=True)
        first.send(PRESS.format(link))
        run.words_of(first)
        second = run.hq_tui(attached=False, world=run.hq2)
        second.send(PRESS.format(link))
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            screen = _screen_of(second)
            if "already used" in " ".join(screen.split()) or WORDS_ROW.search(screen):
                break
            time.sleep(0.1)
        screen = _screen_of(second)
        assert not WORDS_ROW.search(screen), f"a second comparison started:\n{screen}"
        assert "already used" in " ".join(screen.split()), screen
        presenter = _registrar_status(run, link)["presenter"]
        assert presenter == run.hq_id, f"the link was rebound to another key: {presenter}"
        assert run.hq2.roster().get("agents", {}) == {}
        _press_until(first, "y", lambda s: "You confirmed. Waiting for" in s, "y")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(first).split()), "the receipt", 60)


@MARK
def test_local_trust_flags_are_refused_outside_a_live_run(monkeypatch, short_root):
    """AC2-local/ML1: normal mode (no live run at that directory) rejects the local
    flags before any network I/O; the control is the same flags against the live run."""
    binary = _binary()
    evidence = _evidence("26-2-flags-")
    with Scenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        live = run.srv.run(["pair", "--id"])
        assert live.returncode == 0, live.stdout + live.stderr
        env = {**run.srv.env, "S262_RUN": str(short_root / "no-such-run")}
        refused = subprocess.run([str(run.joined), "pair", "--id"], cwd=run.srv.ws, env=env,
                                 capture_output=True, text=True, timeout=30)
        (evidence / "flags-outside-run.txt").write_text(refused.stdout + refused.stderr)
        assert refused.returncode != 0, refused.stdout + refused.stderr
        assert "no live local pairing run" in refused.stderr, refused.stderr


@MARK
def test_the_first_ordinary_frame_is_delivered_to_a_listening_receiver_through_the_handoff_alone(
        monkeypatch, short_root):
    """R3-262-01 / W1 at the receiver: with `listen` on in the receiving daemon, the first
    ordinary application frame a paired peer sends is **accepted by the receiver** (its own
    signed verdict, over the pairing's relay) before the receiver has run any command, probe,
    ping or restart. Neither owner ever staged a route on demand: the handoff alone installed
    them, with the relay owned continuously from the proof lease. The control is the same
    frame to a receiver that has no pairing, which is refused."""
    binary = _binary()
    evidence = _evidence("26-2-receiver-")
    with Scenario(binary, evidence, short_root, monkeypatch, 80, 24) as run:
        # The receiver listens from its first start, before any pairing exists.
        _stop_daemon(run.hq)
        (run.hq.config / "p2p.json").write_text(json.dumps({"listen": True, "agents": {}}) + "\n")
        # The receiver is NOT configured with the run's relay (no `relay.json`): the only thing
        # that can give it that relay is the pairing, owning it continuously from the proof
        # lease through the handoff and for as long as the pairing stands.
        assert not (run.hq.config / "relay.json").exists(), "the receiver was preconfigured"
        run.hq.env["RUSTAIN_CONFIG_DIR"] = harness.operator_config_copy(run.hq.config)
        run._daemon(run.hq)
        srv = run.server_cli()
        link = run.mint_link(srv)
        tui = run.hq_tui(attached=True)
        tui.send(PRESS.format(link))
        run.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        _srv_press_until(srv, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in " ".join(_screen_of(tui).split()), "the receipt", 60)
        for world in (run.srv, run.hq):
            _wait(lambda world=world: _logged(run, world, HANDOFF),
                  f"the pairing's handoff in {world.name}'s daemon")
        # The very first thing that happens on the receiver after its handoff: the server's
        # frame. No command has been run in hq's workspace since the pairing. The frame's
        # delivery waits on the receiver's own consent, so what is observed at the receiver
        # is its operator surface showing the frame's sender waiting for a decision.
        ping = subprocess.Popen(
            [str(run.srv.joined), "peer", "ping", f"agent-{run.hq_id[:8]}"], cwd=run.srv.ws,
            env=run.srv.env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        run.stack.callback(lambda: ping.kill() if ping.poll() is None else None)

        def at_receiver():
            screen = _screen_of(tui)
            return screen if ("Peer consent" in screen and "Consent required" in screen) else None

        try:
            seen = _wait(at_receiver, "the first ordinary frame at the receiver", 25)
        finally:
            (evidence / "hq.first-frame.screen.txt").write_text(_screen_of(tui))
        assert "Consent required" in seen
        for world in (run.srv, run.hq):
            assert not _logged(run, world, ON_DEMAND), f"{world.name} staged a route on demand"
        # The receiver's operator allows it once; the sender then gets the receiver's own
        # signed verdict, carried through the relay.
        _press_until(tui, "y", lambda screen: "Peer consent" not in screen, "allow once")
        out, _ = ping.communicate(timeout=60)
        (evidence / "srv.first-frame.txt").write_text(out)
        assert "accepted." in out and "Carried through the relay" in out, out
