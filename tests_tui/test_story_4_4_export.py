"""Exercise the TUI's Markdown export against a scripted local conversation."""

import re
from pathlib import Path

import harness
from fixtures.scene_provider import SceneStub
from harness import RustainTUI


def test_scene_export_writes_conversation_to_workspace(tmp_path, monkeypatch):
    home = tmp_path / "home"
    workspace = tmp_path / "workspace"
    home.mkdir()
    workspace.mkdir()
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    # Do not copy a checkout .env or forward ambient provider configuration.
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    scene = Path(__file__).resolve().parent / "fixtures" / "scenes" / "smoke.json"
    filename = "test_export.md"
    target = workspace / ".rustain" / "exports" / filename

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        with RustainTUI(
            build=False, workspace=workspace, allowed_tools=[],
            env_overrides=stub.env("scene-ci", home),
        ) as tui:
            assert tui._child.getwinsize() == (24, 80)
            tui.send_message("scene ping")
            tui.wait_until(
                lambda screen: "scene pong" in screen and "Ready" in harness.status_row(screen),
                "the scripted reply and ready status", timeout=30,
            )
            assert not target.exists()
            tui.send_message(f"/export {filename}")
            assert tui.wait_for_export_file(filename), tui.get_screen_text()
            sections = re.split(
                rb"^## (User|Assistant|System) \([^\n]+\)\n\n",
                target.read_bytes(), flags=re.MULTILINE,
            )
            assert sections[1:] == [
                b"User",
                b"scene ping\n\n---\n\n",
                b"Assistant",
                "scene pong — this sentence is in the scene file, not in a model\n\n---\n\n".encode(),
            ]

        turns = [row for row in stub.rows() if "turn" in row]
        assert len(turns) == 1, stub.rows()
        turn = turns[0]
        assert turn["path"] == "/v1/messages" and turn["stream"] is True
        assert turn["persona"] == "scene-ci" and turn["last_user"] == "scene ping"
        assert turn["desync"] is False
