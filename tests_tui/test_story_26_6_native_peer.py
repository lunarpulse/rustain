"""Story 26.6 slice 2: the operator's `/team send` to native A2A 1.0 peers, in a PTY.

Front door: the real `rustain` binary (built with ``--features a2a``), a roster
entry with ``allowV1`` in the user profile, the typed ``/team send <alias> <text>`` command. The peer
is either the stdlib stand-in (captured shapes, hermetic) or the official Python
SDK 1.4.1 peer (``RUSTAIN_A2A_V1_REFERENCE_PYTHON`` = an interpreter with
``a2a-sdk[http-server,signing]==1.4.1`` and uvicorn). The lying-hybrid proof can only
be built with the stand-in: a reference SDK cannot be made to refuse its own version.

Assertions are on what the peer actually received (requests, headers, texts) and on
what the operator's screen showed; never on served prose.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import pytest

import harness
from fixtures.a2a_v1_peers import ReferencePeer, StandInPeer
from fixtures.scene_provider import SceneStub
from harness import RustainTUI, stop_process_group
from test_story_19_18b_input_required_smoke import _tui as _attached_tui
from test_story_19_18b_input_required_smoke import _world

pytestmark = pytest.mark.a2a_binary

REFERENCE_PYTHON = os.environ.get("RUSTAIN_A2A_V1_REFERENCE_PYTHON")
LEGACY_REFERENCE_PYTHON = os.environ.get("RUSTAIN_A2A_V03_REFERENCE_PYTHON")
EVIDENCE = os.environ.get("RUSTAIN_26_6_EVIDENCE_DIR")
PEERS = [
    "stand-in",
    pytest.param(
        "reference-sdk",
        marks=pytest.mark.skipif(
            not REFERENCE_PYTHON,
            reason="needs RUSTAIN_A2A_V1_REFERENCE_PYTHON (an interpreter with a2a-sdk 1.4.1)",
        ),
    ),
]


def _wait(predicate, diagnostic, timeout=30):
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value:
            return value
        assert time.monotonic() < deadline, diagnostic()
        time.sleep(0.05)


def _command(tui, text):
    tui.send("\x1b[200~" + text + "\x1b[201~")
    tui.send("\r")


NOT_READY = "may still be in flight"


def _send_when_ready(tui, watch, command, delivered, timeout=60):
    """Type `command` once the sender's roster can take it, without waiting a fixed time.

    Boot discovery has no operator-visible ready signal, but a send that arrives before
    it settled is refused *before any dispatch* with a fixed text (`NOT_READY`). So the
    readiness gate is that observed refusal: type, wait for the peer to have received the
    work or for the refusal, and type again only after the refusal."""
    deadline = time.monotonic() + timeout
    while True:
        mark = len(watch.screens)
        _command(tui, command)
        while True:
            watch.poll()
            if delivered():
                return
            if any(NOT_READY in screen for screen in watch.screens[mark:]):
                break
            assert time.monotonic() < deadline, "\n---\n".join(watch.screens[-3:])
            time.sleep(0.05)  # poll cadence only
        assert time.monotonic() < deadline, "the roster never became ready"


class _Watch:
    """Every screen the operator could have seen, so a transient notice is kept."""

    def __init__(self, tui):
        self.tui = tui
        self.screens: list[str] = []

    def poll(self) -> str:
        screen = self.tui.get_screen_text()
        if not self.screens or self.screens[-1] != screen:
            self.screens.append(screen)
        return screen

    def seen(self, needle: str) -> bool:
        self.poll()
        return any(needle in screen for screen in self.screens)


def _profile_roster(agents: dict) -> str:
    """The user profile that holds the roster's authority settings (D-133).

    ``allowV1`` and pins are read from the user profile only: a workspace
    ``.rustain/a2a.json`` that carries them is ignored with a notice. The profile is the
    built-in ``coding`` one plus one ``[tools.config.a2a.<alias>]`` table per peer."""
    lines = [
        'name = "coding"',
        'extends = "base"',
        "[persona]", 'adapter = "coding"',
        "[memory]", 'adapter = "project-scoped"',
        "[session]", 'adapter = "workspace"',
        "[tools]", 'adapter = "composite"',
        "[overrides]", "default_plan_mode = false",
    ]
    for alias, agent in agents.items():
        lines += [f"[tools.config.a2a.{alias}]", f"url = {json.dumps(agent['url'])}"]
        if agent.get("allowV1"):
            lines.append("allow_v1 = true")
        pin = agent.get("pinnedKey")
        if pin:
            lines += [f"[tools.config.a2a.{alias}.pinned_key]"]
            lines += [f"{key} = {json.dumps(value)}" for key, value in pin.items()]
    return "\n".join(lines) + "\n"


def _write_profile_roster(config: Path, agents: dict) -> None:
    (config / "profiles").mkdir(parents=True, exist_ok=True)
    (config / "profiles" / "coding.toml").write_text(_profile_roster(agents))


def _start(stack: ExitStack, tmp_path: Path, request, agents: dict):
    binary = Path(os.environ.get("RUSTAIN_TUI_BINARY", harness.BINARY)).resolve()
    sender = tmp_path / "sender"
    sender.mkdir()
    # HOME outside /tmp (a sandbox writable root containing HOME makes writes unbounded).
    home = Path(tempfile.mkdtemp(prefix="tp-26-6-home-", dir="/var/tmp"))
    request.addfinalizer(lambda: shutil.rmtree(home, ignore_errors=True))
    scene = tmp_path / "scene.json"
    scene.write_text(json.dumps({"scene": "26-6-native-peer", "personas": {"sender": {"turns": []}}}))
    stub = stack.enter_context(SceneStub(scene, tmp_path / "requests.jsonl"))
    data = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".rustain_26_6_data_", dir=Path.home())))
    if EVIDENCE:
        # Retain the sender's logs and journals for the evidence receipt.
        request.addfinalizer(lambda: shutil.copytree(
            sender, Path(EVIDENCE) / f"sender-{request.node.name}", dirs_exist_ok=True,
            ignore=shutil.ignore_patterns("*.sock", ".env")))
    (sender / ".env").write_text("")
    (sender / ".rustain").mkdir()
    _write_profile_roster(sender / ".rustain", agents)
    tui = stack.enter_context(RustainTUI(
        build=False, binary=binary, workspace=sender, allowed_tools=[],
        env_overrides={**stub.env("sender", home), "RUSTAIN_DATA_DIR": str(data / "sender"),
                       "RUSTAIN_SANDBOX__ADAPTER": "noop"},
        timeout=30))
    raw = stack.enter_context((tmp_path / "terminal.txt").open("w"))
    tui.child.logfile_read = raw
    assert tui.wait_for_screen("Type a message to start.", 30), tui.get_screen_text()
    return tui, sender


def _keep(tmp_path: Path, name: str, watch: _Watch, wire: str) -> None:
    if not EVIDENCE:
        return
    target = Path(EVIDENCE) / name
    target.mkdir(parents=True, exist_ok=True)
    (target / "screens.txt").write_text(("\n" + "=" * 40 + "\n").join(watch.screens))
    (target / "peer-wire.txt").write_text(wire)
    if (tmp_path / "terminal.txt").exists():
        shutil.copy(tmp_path / "terminal.txt", target / "terminal.raw.txt")


@pytest.mark.parametrize("peer_kind", PEERS)
def test_team_send_finishes_and_shows_reference_task_in_each_dialect(peer_kind, tmp_path, request):
    """AC3 (native half): the peer receives `finish` once, the task completes on the
    fixture's release, and the operator sees the observed states beside the receipt."""
    peer_dir = tmp_path / "peer"
    peer_dir.mkdir()
    with ExitStack() as stack:
        if peer_kind == "stand-in":
            peer = StandInPeer("native", peer_dir)
            stack.callback(peer.close)
            agent = {"url": peer.origin, "allowV1": True}
        else:
            peer = ReferencePeer(REFERENCE_PYTHON, peer_dir, sign=True)
            stack.callback(peer.close)
            # The reference card is SDK-signed: a pinned boot verifies it strictly.
            agent = {"url": peer.origin, "allowV1": True, "pinnedKey": peer.pin()}
        tui, _sender = _start(stack, tmp_path, request, {"ref": agent})
        watch = _Watch(tui)

        if peer_kind == "stand-in":
            _wait(lambda: any(r["method"] == "GET" for r in peer.requests), tui.get_screen_text)
            card_gets = [r for r in peer.requests if r["method"] == "GET"]
            assert card_gets[0]["headers"].get("a2a-version") == "1.0"
        else:
            _wait(lambda: "GET /.well-known/agent-card.json" in peer.wire, tui.get_screen_text)
        _send_when_ready(tui, watch, "/team send ref finish", lambda: peer.texts_received() == ["finish"])
        # The receipt: an item-less peer's first answer is an accepted send.
        _wait(lambda: watch.seen("accepted"), lambda: "\n---\n".join(watch.screens[-3:]))
        # The observed states, correlated to the task the peer returned.
        _wait(lambda: watch.seen("working"),
              lambda: "\n---\n".join(watch.screens[-3:]) + "\nPEER: " + (
                  json.dumps([(r["method"], r["path"], r["body"][:200]) for r in peer.requests])
                  if peer_kind == "stand-in" else peer.wire[-3000:]),
              timeout=30)
        assert watch.seen("A2A task on `ref`"), "the observation names the peer alias"
        assert not watch.seen("completed"), "nothing is claimed complete while the peer works"

        peer.release.write_text("go")
        _wait(lambda: watch.seen("completed"), lambda: "\n---\n".join(watch.screens[-3:]), timeout=30)

        texts = peer.texts_received()
        assert texts == ["finish"], texts
        if peer_kind == "stand-in":
            sends = peer.rpc_calls("SendMessage")
            gets = peer.rpc_calls("GetTask")
            assert len(sends) == 1 and gets, (len(sends), len(gets))
            assert not peer.rpc_calls("message/send") and not peer.rpc_calls("tasks/get")
            assert sends[0]["json"]["params"]["configuration"] == {"returnImmediately": True}
            for call in sends + gets:
                assert call["headers"].get("a2a-version") == "1.0"
            task_id = next(iter(peer.tasks))  # the one task the peer minted
            assert all(call["json"]["params"] == {"id": task_id} for call in gets)
            assert watch.seen(task_id[:8]), "the observation carries the id the peer returned"
        else:
            wire = peer.wire
            assert wire.count('"method":"SendMessage"') == 1
            assert wire.count('"method":"GetTask"') >= 1
            assert '"method":"message/send"' not in wire
            # Every request, the card GET and each POST, asked for 1.0.
            assert wire.count("a2a-version: 1.0") == wire.count("POST /rpc") + wire.count("GET /.well-known")
            assert "TASK_STATE_WORKING" in wire and "TASK_STATE_COMPLETED" in wire
        _keep(tmp_path, f"native-finish-{peer_kind}", watch,
              peer.wire if peer_kind != "stand-in" else json.dumps(peer.requests, indent=1))


@pytest.mark.parametrize("peer_kind", PEERS)
def test_an_immediate_task_and_a_message_answer_are_not_observed(peer_kind, tmp_path, request):
    """AC3 negative controls: no spurious poll and no invented task."""
    peer_dir = tmp_path / "peer"
    peer_dir.mkdir()
    with ExitStack() as stack:
        if peer_kind == "stand-in":
            peer = StandInPeer("native", peer_dir)
        else:
            peer = ReferencePeer(REFERENCE_PYTHON, peer_dir, sign=False)
        stack.callback(peer.close)
        tui, _sender = _start(stack, tmp_path, request, {"ref": {"url": peer.origin, "allowV1": True}})
        watch = _Watch(tui)
        _send_when_ready(tui, watch, "/team send ref now", lambda: peer.texts_received() == ["now"])
        _wait(lambda: watch.seen("accepted"), lambda: "\n---\n".join(watch.screens[-2:]))
        _command(tui, "/team send ref answer")
        _wait(lambda: peer.texts_received() == ["now", "answer"], tui.get_screen_text)
        # The structural witness that no observer starts for an immediate task or a
        # message answer is the Rust counter (`an_opted_out_peer_and_an_item_bearing_
        # answer_never_start_an_observer`); this screen check is bounded evidence only:
        # a third send is not an ordering barrier for a spawned observer.
        _command(tui, "/team send ref answer")
        _wait(lambda: peer.texts_received() == ["now", "answer", "answer"], tui.get_screen_text)
        watch.poll()
        assert not watch.seen("A2A task on"), "no task is invented for an immediate answer"
        if peer_kind == "stand-in":
            assert not peer.rpc_calls("GetTask")
        else:
            assert '"method":"GetTask"' not in peer.wire


def test_a_lying_hybrid_gets_one_native_dispatch_and_no_legacy_replay(tmp_path, request):
    """AC8: the native interface refuses the version; the legacy interface that would
    accept the work is never dialled, and discovery is not repeated."""
    peer_dir = tmp_path / "peer"
    peer_dir.mkdir()
    with ExitStack() as stack:
        peer = StandInPeer("lying-hybrid", peer_dir)
        stack.callback(peer.close)
        tui, _sender = _start(stack, tmp_path, request, {"hybrid": {"url": peer.origin, "allowV1": True}})
        watch = _Watch(tui)
        _wait(lambda: any(r["method"] == "GET" for r in peer.requests), tui.get_screen_text)
        _send_when_ready(tui, watch, "/team send hybrid work", lambda: len(peer.posts("/native")) == 1)
        # The outcome is shown only after the one send call ended, so no retry
        # can follow it (a retry would be inside that call).
        _wait(lambda: watch.seen("no usable answer"), lambda: "\n---\n".join(watch.screens[-2:]))
        assert len(peer.posts("/native")) == 1, "at most one work dispatch"
        assert peer.posts("/legacy") == [], "no legacy retry after a native failure"
        assert len([r for r in peer.requests if r["method"] == "GET"]) == 1, "no write-path discovery"
        _keep(tmp_path, "lying-hybrid", watch, json.dumps(peer.requests, indent=1))


@pytest.mark.skipif(
    not LEGACY_REFERENCE_PYTHON,
    reason="needs RUSTAIN_A2A_V03_REFERENCE_PYTHON (an interpreter with a2a-sdk 0.3.24)",
)
def test_a_legacy_reference_peer_with_the_setting_on_is_still_spoken_to_in_0_3(tmp_path, request):
    """AC3 (legacy half): a 0.3.24 reference peer that is opted in selects the legacy
    dialect from its card, receives `finish` once as `message/send` with no version
    header, and its blocking send returns the finished task: 0.3 timing is unchanged,
    so nothing is observed."""
    peer_dir = tmp_path / "peer"
    peer_dir.mkdir()
    with ExitStack() as stack:
        peer = ReferencePeer(LEGACY_REFERENCE_PYTHON, peer_dir, sign=False, script="a2a_v03_reference_peer.py")
        stack.callback(peer.close)
        tui, _sender = _start(stack, tmp_path, request, {"ref": {"url": peer.origin, "allowV1": True}})
        watch = _Watch(tui)
        _wait(lambda: "GET /.well-known/agent-card.json" in peer.wire, tui.get_screen_text)
        _send_when_ready(tui, watch, "/team send ref finish", lambda: peer.texts_received() == ["finish"])
        # The peer holds the request until released, so no receipt can exist yet.
        assert not watch.seen("accepted"), "a blocking 0.3 send has no receipt before the peer finishes"
        peer.release.write_text("go")
        _wait(lambda: watch.seen("accepted"), lambda: "\n---\n".join(watch.screens[-2:]))
        wire = peer.wire
        assert peer.texts_received() == ["finish"]
        assert wire.count('"method":"message/send"') == 1
        assert '"method":"SendMessage"' not in wire and '"method":"GetTask"' not in wire
        # Only the discovery request asked for 1.0; the legacy send carries no version header.
        assert wire.count("a2a-version: 1.0") == 1
        assert not watch.seen("A2A task on")
        _keep(tmp_path, "legacy-finish-reference-0.3.24", watch, wire)


def test_an_attached_operator_sees_the_same_native_task_observation(tmp_path, request):
    """AC3 through the daemon path: the roster lives in a running daemon, the operator is a
    TUI attached to it, and `/team send` runs in the daemon (`coordinate_send` behind the
    attach protocol). The daemon's observation notices must reach the attached screen."""
    binary = Path(os.environ.get("RUSTAIN_TUI_BINARY", harness.BINARY)).resolve()
    peer_dir = tmp_path / "peer"
    peer_dir.mkdir()
    evidence = tmp_path / "evidence"
    evidence.mkdir()
    with ExitStack() as stack:
        peer = StandInPeer("native", peer_dir)
        stack.callback(peer.close)
        scene = tmp_path / "scene.json"
        scene.write_text(json.dumps({"scene": "26-6-attached", "personas": {"sender": {"turns": []}}}))
        stub = stack.enter_context(SceneStub(scene, tmp_path / "requests.jsonl"))
        workspace, config, env = _world(tmp_path, "sender", stub, evidence)
        _write_profile_roster(config, {"ref": {"url": peer.origin, "allowV1": True}})
        # The profile must live outside every root the agent can write.
        env["RUSTAIN_CONFIG_DIR"] = harness.operator_config_copy(config)
        logfile = evidence / "daemon.log"
        log = stack.enter_context(logfile.open("w"))
        daemon = subprocess.Popen([str(binary), "daemon", "start", "--foreground"], cwd=workspace, env=env,
                                  stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        stack.callback(stop_process_group, daemon)

        def running():
            assert daemon.poll() is None, logfile.read_text()
            status = subprocess.run([str(binary), "daemon", "status"], cwd=workspace, env=env,
                                    capture_output=True, text=True, timeout=5)
            return status.returncode == 0 and "running" in (status.stdout + status.stderr).lower()

        _wait(running, logfile.read_text, timeout=45)
        _wait(lambda: any(r["method"] == "GET" for r in peer.requests), logfile.read_text)
        tui = _attached_tui(stack, binary, workspace, env, evidence, "sender", attached=True)
        watch = _Watch(tui)
        _send_when_ready(tui, watch, "/team send ref finish", lambda: peer.texts_received() == ["finish"])
        _wait(lambda: watch.seen("accepted"), lambda: "\n---\n".join(watch.screens[-3:]))
        _wait(lambda: watch.seen("working"), lambda: "\n---\n".join(watch.screens[-3:]), timeout=30)
        assert not watch.seen("completed"), "nothing is claimed complete while the peer works"
        peer.release.write_text("go")
        _wait(lambda: watch.seen("completed"), lambda: "\n---\n".join(watch.screens[-3:]), timeout=30)
        assert peer.texts_received() == ["finish"]
        assert len(peer.rpc_calls("SendMessage")) == 1 and peer.rpc_calls("GetTask")
        assert not peer.rpc_calls("message/send")
        _keep(tmp_path, "attached-native-finish-stand-in", watch, json.dumps(peer.requests, indent=1))
