"""Offline Landlock workspace-write and rewind witness.

Prerequisites: Linux with Landlock ABI 3+, a rustain binary built with the
`sandbox` feature, and the tests_tui Python dependencies (including pytest,
pexpect and pyte). From the repository root, use an already-built binary:

    RUSTAIN_TUI_BINARY=/absolute/path/to/rustain python -m pytest -q \
        tests_tui/test_story_23_1_workspace_worker.py

The binary override is required: the suite's autouse fixture otherwise runs
cargo build. The provider is localhost-only and uses a synthetic credential.
"""

import json
import os
import sys
from tempfile import TemporaryDirectory
from pathlib import Path

import pytest

import harness
from fixtures.scene_provider import SceneStub
from harness import RustainTUI, status_row
from journeys._lib import present_decision


PERSONA = "scene-workspace-worker"


@pytest.fixture(scope="session", autouse=True)
def build_binary():
    """Override the suite's build fixture: this witness never invokes cargo."""
    binary = os.environ.get("RUSTAIN_TUI_BINARY")
    if not binary or not Path(binary).is_file():
        pytest.fail("Set RUSTAIN_TUI_BINARY to an existing, already-built rustain binary")


@pytest.fixture
def external_home():
    # /tmp is in Bash/MCP's writable ceiling, not a trusted store location.
    with TemporaryDirectory(prefix=".rustain-d44-tui-", dir=Path.home()) as home:
        yield Path(home)


def _turn(expect, content, reason):
    return {
        "expect": expect,
        "content": content,
        "stop_reason": reason,
        "usage": {"input_tokens": 20, "output_tokens": 20},
    }


def _text(expect, text):
    return _turn(expect, [{"type": "text", "text": text}], "end_turn")


def _write(expect, path, content):
    return _turn(expect, [{
        "type": "tool_use", "name": "Write",
        "input": {"file_path": str(path), "content": content},
    }], "tool_use")


@pytest.mark.skipif(sys.platform != "linux", reason="Landlock witness requires Linux")
def test_workspace_write_and_rewind_with_required_landlock(tmp_path, monkeypatch, external_home):
    workspace = tmp_path / "workspace"
    home = external_home
    workspace.mkdir()
    empty = workspace / "empty.txt"
    created = workspace / "created.txt"
    conflict = workspace / "conflict.txt"
    empty.write_bytes(b"")
    conflict.write_bytes(b"original conflict\n")
    assert not created.exists()

    scene = tmp_path / "scene.json"
    scene.write_text(json.dumps({
        "scene": "workspace-worker-rewind",
        "personas": {PERSONA: {"turns": [
            _text("seed workspace rewind", "SEED_TURN_DONE"),
            _write("write workspace files", empty, "written to empty\n"),
            _write("Successfully wrote", created, "new file\n"),
            _write("Successfully wrote", conflict, "tool version\n"),
            _text("Successfully wrote", "WRITE_TURN_DONE"),
        ]}},
    }), encoding="utf-8")

    # The harness normally merges the developer's .env and process credentials.
    # Give the child only a minimal OS environment plus SceneStub's overrides.
    safe_env = {key: os.environ[key] for key in ("PATH", "TERM", "LANG", "LC_ALL")
                if key in os.environ}
    monkeypatch.setattr(harness, "_load_env", lambda: safe_env.copy())
    (workspace / ".env").write_text("", encoding="utf-8")

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        env = stub.env(PERSONA, home)
        env.update({
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "RUSTAIN_DATA_DIR": str(home / "data"),
        })
        with RustainTUI(
            fresh=True, build=False, workspace=workspace, allowed_tools=["Write"],
            env_overrides=env, extra_args=["--sandbox-adapter", "landlock"], timeout=60,
        ) as tui:
            tui.wait_until(lambda screen: "Ready" in status_row(screen), "TUI ready", timeout=60)
            tui.send_message("seed workspace rewind")
            # Scripted prose is only a synchronization marker, not evidence.
            tui.wait_until(lambda screen: "SEED_TURN_DONE" in screen and
                           "Ready" in status_row(screen), "seed turn complete", timeout=60)
            tui.send_message("write workspace files")
            tui.wait_until(lambda screen: "WRITE_TURN_DONE" in screen and
                           "Ready" in status_row(screen), "write turn complete", timeout=60)

            assert empty.read_bytes() == b"written to empty\n"
            assert created.read_bytes() == b"new file\n"
            assert conflict.read_bytes() == b"tool version\n"
            conflict.write_bytes(b"external edit\n")

            tui.chat_mode()
            tui.jump_top()
            tui.send("R")
            preview = present_decision(
                tui, "Rewind", ("[y] Rewind", "Files that will be reverted",
                                "empty.txt", "created.txt", "conflict.txt"), timeout=30,
            )
            assert "modified externally" in preview, preview
            # Preview is non-mutating, including the externally edited file.
            assert empty.read_bytes() == b"written to empty\n"
            assert created.read_bytes() == b"new file\n"
            assert conflict.read_bytes() == b"external edit\n"

            tui.send("y")
            tui.wait_until(lambda screen: "Rewound to message" in screen,
                           "rewind confirmation", timeout=30)
            assert empty.read_bytes() == b""
            assert not created.exists()
            assert conflict.read_bytes() == b"external edit\n"

        turns = [row for row in stub.rows() if "turn" in row]
        assert [row["turn"] for row in turns] == [1, 2, 3, 4, 5], turns
        assert all(not row.get("desync") for row in turns), turns
        assert [row["tool_results"] for row in turns] == [0, 0, 1, 1, 1], turns
