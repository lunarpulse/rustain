"""Story 22.2: the effort experience through the real binary (80x24 and 120x30).

A scene provider speaks the OpenAI-compatible wire (OpenRouter, Chat route) and logs the
reasoning effort each request carried. What the product painted, saved and sent is the
evidence; what the stub was told to say is not. The model is one no catalogue layer knows,
so the supported levels are the unverified trio ``default / low / medium / high``.

The PTY byte proof of the registry-declared chord is ``Ctrl+X`` ``f`` = ``0x18`` ``0x66``.
"""
import json
import sys
import time
from pathlib import Path

import harness
import pytest

sys.path.insert(0, str(Path(__file__).parent))

from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import CTRL_X, DOWN, ENTER, ESC

SCENE = Path(__file__).parent / "fixtures" / "scenes" / "effort_tui.json"
PERSONA = "scene-ci-effort"
MODEL = "anthropic/claude-sonnet-4.6"


def _write_config(workspace: Path, stub_url: str) -> None:
    rustain_dir = workspace / ".rustain"
    rustain_dir.mkdir(parents=True, exist_ok=True)
    (rustain_dir / "config.toml").write_text(
        "[permissions]\n"
        "always_tools = []\n"
        "\n"
        "[provider.openrouter]\n"
        'kind = "openrouter"\n'
        'provider_id = "openrouter"\n'
        f'model_id = "{MODEL}"\n'
        'api_key_env = "OPENROUTER_API_KEY"\n'
        f'base_url = "{stub_url}/v1"\n'
        "enabled = true\n"
    )


def _env(stub_url: str, home: Path) -> dict[str, str]:
    return {
        "ANTHROPIC_AUTH_TOKEN": "",
        "ANTHROPIC_API_KEY": "",
        "ANTHROPIC_BASE_URL": "",
        "ANTHROPIC_DEFAULT_SONNET_MODEL": "",
        "RUSTAIN_MODELS_DEV_URL": stub_url,
        "RUSTAIN_OPENROUTER_RESPONSES": "0",
        "OPENROUTER_API_KEY": PERSONA,
        "HOME": str(home),
        "NO_COLOR": "1",
    }


def _wait(tui, predicate, label, timeout=60):
    deadline = time.monotonic() + timeout
    while True:
        screen = tui.get_screen_text()
        if predicate(screen):
            return screen
        assert time.monotonic() < deadline, f"Timed out waiting for {label}:\n{screen}"
        time.sleep(0.1)


def _turn_rows(stub):
    # The product's title call is a utility request (it never carries an effort).
    return [
        row
        for row in stub.rows()
        if row.get("wire") == "openai" and "turn" in row and row.get("kind") != "title"
    ]


def _efforts(stub):
    return [row["effort"] for row in _turn_rows(stub)]


@pytest.fixture
def stub(tmp_path):
    instance = SceneStub(SCENE, tmp_path / "requests.jsonl").start()
    instance.expect_status = 0
    try:
        yield instance
    finally:
        assert instance.stop() == instance.expect_status, instance.rows()


def _tui(stub, tmp_path, monkeypatch, columns, rows):
    monkeypatch.setattr(harness, "TERM_COLS", columns)
    monkeypatch.setattr(harness, "TERM_ROWS", rows)
    home = tmp_path / "home"
    home.mkdir()
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    _write_config(workspace, stub.url)
    return workspace, RustainTUI(
        fresh=True,
        build=False,
        workspace=workspace,
        allowed_tools=[],
        env_overrides=_env(stub.url, home),
        timeout=60,
    )


def _status_row(screen):
    return next(line for line in screen.splitlines() if "Normal" in line and "effort" in line)


def _saved_effort(tui):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        for session in tui.session_ids():
            for path in (
                tui.sessions_dir() / session / "conversation.json",
                tui.sessions_dir() / f"{session}.meta.json",
            ):
                if path.exists():
                    doc = json.loads(path.read_text())
                    if doc.get("turns") and "effort" in doc:
                        return doc["effort"]
        time.sleep(0.25)
    return None


def test_chord_panel_chip_and_the_next_turns_request_at_80x24(stub, tmp_path, monkeypatch):
    workspace, tui = _tui(stub, tmp_path, monkeypatch, 80, 24)
    with tui:
        (workspace / ".env").unlink(missing_ok=True)
        assert (tui._screen.columns, len(tui._screen.display)) == (80, 24)
        # An unset effort reads `effort D` (default is not off) and sends no effort field.
        tui.send_message("effort one")
        screen = _wait(tui, lambda s: "EF22-ONE-REPLY" in s and "Ready" in s, "the first turn")
        assert "effort D" in _status_row(screen), screen
        assert _efforts(stub) == [None], stub.rows()

        # Ctrl+X f: 0x18 0x66 cycles default -> low on a model whose tiers are unknown.
        assert CTRL_X + "f" == "\x18f"
        tui.send(CTRL_X + "f")
        screen = _wait(
            tui,
            lambda s: "Effort: low, unverified; next turn." in s and "effort L?" in s,
            "the cycle notice and the chip",
        )
        assert "effort L?" in _status_row(screen), screen

        # The next turn carries what the chord chose, on the OpenRouter object shape.
        tui.send_message("effort two")
        _wait(tui, lambda s: "EF22-TWO-REPLY" in s and "Ready" in s, "the second turn")
        assert _efforts(stub) == [None, "low"], stub.rows()

        # /effort opens the panel: requested/effective, timing, supported levels only.
        tui.send_message("/effort")
        if "Requested: low" not in tui.get_screen_text():
            tui.send(ENTER)  # the first Enter accepted the slash popup's suggestion
        screen = _wait(tui, lambda s: "Requested: low" in s, "the effort panel")
        for needle in (
            "Effort",
            "Effective: low",
            "Applies: next turn",
            "(*) low",
            "( ) default",
            "( ) medium",
            "( ) high",
            "Common provisional choice; unverified",
        ):
            assert needle in screen, f"{needle!r} missing:\n{screen}"
        for unsupported in ("( ) xhigh", "( ) minimal", "( ) max", "( ) off"):
            assert unsupported not in screen, screen
        # Down to `medium`, Enter applies it; the panel stays open and shows the change.
        tui.send(DOWN)
        tui.send(ENTER)
        screen = _wait(
            tui,
            lambda s: "Requested: medium" in s and "(*) medium" in s,
            "applied medium",
        )
        assert "(*) medium" in screen, screen
        tui.send(ESC)
        # Once a title and a profile crowd the 80-column row the chip yields whole (never half).
        screen = _wait(tui, lambda s: "Requested: medium" not in s, "the panel closed")
        assert "effort M" not in screen or "effort M?" in screen, screen

        tui.send_message("effort three")
        _wait(tui, lambda s: "EF22-THREE-REPLY" in s and "Ready" in s, "the third turn")
        assert _efforts(stub) == [None, "low", "medium"], stub.rows()

        # The conversation carries it: the saved file names the choice.
        assert _saved_effort(tui) == "medium"


def test_the_chip_spells_itself_out_at_wide_columns(stub, tmp_path, monkeypatch):
    # The words are for a row with room: the `^X menu` tail outranks the chip, so the
    # spelled-out form (34 cells) needs the tail and the facts beside it (a profile, a long
    # model) to leave that much; 140 columns does on every host configuration.
    workspace, tui = _tui(stub, tmp_path, monkeypatch, 140, 30)
    with tui:
        (workspace / ".env").unlink(missing_ok=True)
        assert (tui._screen.columns, len(tui._screen.display)) == (140, 30)
        screen = _wait(tui, lambda s: "effort default" in s, "the default chip")
        assert "effort default" in _status_row(screen), screen
        tui.send(CTRL_X + "f")
        screen = _wait(tui, lambda s: "effort low selected, unverified" in s, "the wide chip")
        row = _status_row(screen)
        chip = row[row.index("effort low") :].split("\u2502")[0].strip()
        assert chip == "effort low selected, unverified" and chip.isascii(), row
        # Nothing was sent: only a turn carries the effort.
        assert _efforts(stub) == []
        # The chord walks on forward; `default` ends the cycle.
        for expected in ("medium", "high"):
            tui.send(CTRL_X + "f")
            _wait(tui, lambda s, e=expected: f"effort {e} selected, unverified" in s, f"the {expected} chip")
        tui.send(CTRL_X + "f")
        screen = _wait(tui, lambda s: "Effort: default." in s, "back to default")
        assert "effort default" in _status_row(screen), screen
