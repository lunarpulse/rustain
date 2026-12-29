"""The daemon answers the operator's standing grants, as the standalone terminal does.

Real binaries, real terminal. A scripted provider asks for one `Bash` call per turn; everything
else (the config, the permission card, the key `a`, the save, the second daemon start) is the
product's own. Two daemon starts over one config directory:

* a `[permissions] always_tools = ["Bash"]` in the operator's config runs the call with no card;
* with no grant, the card appears, `a` allows it and saves it, and after the daemon is stopped
  and started again the same call runs with no card.

Set RUSTAIN_TUI_BINARY (a debug binary is enough). Evidence is kept like the 19.20c witness
(RUSTAIN_19_20C_EVIDENCE).
"""
from contextlib import ExitStack
import json
import os

import pytest

import harness
from fixtures.scene_provider import SceneStub
from harness import send_pty_command, wait_until
from test_story_19_20c_exact_approval import Evidence, _daemon, _tui
from test_story_26_2_pairing import _press_until

CARD = "Decision: Permission"

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
    import tomli as tomllib


def _turn(expect, content, stop):
    return {"expect": expect, "content": content, "stop_reason": stop,
            "usage": {"input_tokens": 10, "output_tokens": 10}}


def _scene(path, canary, tags):
    turns = []
    for tag in tags:
        call = {"type": "tool_use", "name": "Bash",
                "input": {"command": f"printf '{tag}\\n' >> {canary}"}}
        turns.append(_turn("RUN-" + tag, [call], "tool_use"))
        turns.append(_turn("e", [{"type": "text", "text": "tool result received " + tag}], "end_turn"))
    path.write_text(json.dumps({"scene": "daemon-standing-grants", "personas": {
        "operator": {"turns": turns}}}))


def _world(stack, tmp_path, config, tags):
    home, ws = tmp_path / "home", tmp_path / "ws"
    home.mkdir()
    (ws / ".rustain").mkdir(parents=True)
    (ws / ".env").write_text("")
    (ws / ".rustain/config.toml").write_text(config + "\n[notifications]\ninfo_ttl_secs = 30\n")
    scene = tmp_path / "scene.json"
    canary = ws / "canary.txt"  # the sandbox lets tools write only the workspace
    _scene(scene, canary, tags)
    stub = stack.enter_context(SceneStub(scene, tmp_path / "requests.jsonl"))
    config_dir = harness.operator_config_copy(ws / ".rustain")
    env = {**os.environ, **stub.env("operator", home), "RUSTAIN_CONFIG_DIR": config_dir,
           "RUSTAIN_DATA_DIR": str(tmp_path / "data"),
           "RUSTAIN_LOG_PATH": str(tmp_path / "runtime.log")}
    return ws, stub, env, canary, config_dir


def _finished(stub, turn):
    return any(row.get("turn") == turn and row.get("tool_results") == 1 for row in stub.rows())


def _run(tui, stub, tag, turn):
    """Ask for the call; the screen's verdict: whether a permission card showed before it ran."""
    send_pty_command(tui, "RUN-" + tag)
    wait_until(lambda: CARD in tui.get_screen_text() or "Needs you (" in tui.get_screen_text()
               or _finished(stub, turn), tui.get_screen_text, 60)
    return _finished(stub, turn) is False


def _open_card(tui):
    if CARD not in tui.get_screen_text():
        tui.send("\x18q")
        wait_until(lambda: "Permission" in tui.get_screen_text()
                   and "Needs you" in tui.get_screen_text(), tui.get_screen_text)
        tui.send("\r")
    wait_until(lambda: "[a] Always" in tui.get_screen_text(), tui.get_screen_text, 60)


def _no_card(tui):
    screen = tui.get_screen_text()
    assert CARD not in screen and "Needs you (" not in screen, screen


@pytest.mark.timeout(300)
def test_a_config_grant_runs_a_bash_call_in_the_daemon_with_no_card(tmp_path, monkeypatch):
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    evidence = Evidence("daemon-config-grant")
    with ExitStack() as stack:
        ws, stub, env, canary, _ = _world(
            stack, tmp_path, '[permissions]\nalways_tools = ["Bash"]\n', ["A"])
        _daemon(stack, ws, env, tmp_path)
        tui = _tui(stack, ws, env, evidence, attached=True)
        asked = _run(tui, stub, "A", 2)
        wait_until(lambda: _finished(stub, 2), tui.get_screen_text, 60)
        assert not asked, "the granted call waited for a card"
        assert canary.read_text() == "A\n"
        _no_card(tui)


@pytest.mark.timeout(480)
def test_an_always_given_on_a_card_survives_a_daemon_restart(tmp_path, monkeypatch):
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    evidence = Evidence("daemon-always-restart")
    with ExitStack() as stack:
        ws, stub, env, canary, config_dir = _world(
            stack, tmp_path, '[permissions]\nalways_tools = []\n', ["A", "B"])
        # First daemon start: no grant, so the call waits for the card; `a` allows and saves it.
        with ExitStack() as first:
            _daemon(first, ws, env, tmp_path)
            tui = _tui(first, ws, env, evidence, attached=True, name="first")
            assert _run(tui, stub, "A", 2), "no grant: the call must wait for a card"
            _open_card(tui)
            _press_until(tui, "a", lambda screen: CARD not in screen, "`a` on the card", 30)
            wait_until(lambda: _finished(stub, 2), tui.get_screen_text, 60)
            assert canary.read_text() == "A\n"
        with open(os.path.join(config_dir, "config.toml"), "rb") as written:
            saved = tomllib.load(written)
        assert "Bash" in saved["permissions"]["always_tools"], saved
        # Second daemon start over the same config: the saved grant answers the call.
        with ExitStack() as second:
            _daemon(second, ws, env, tmp_path)
            tui = _tui(second, ws, env, evidence, attached=True, name="second")
            asked = _run(tui, stub, "B", 4)
            wait_until(lambda: _finished(stub, 4), tui.get_screen_text, 60)
            assert not asked, "the saved grant did not answer after the restart"
            assert canary.read_text() == "A\nB\n"
            _no_card(tui)
