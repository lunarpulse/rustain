"""Exercise tab creation, switching, and close through the native TUI."""

import json
import re
import time

import harness
from decision_frame_helpers import has_row, rows
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import CTRL_P, CTRL_T, ENTER, ESC, Chat


# ── Hermetic scene proof: tab switching and close keep each transcript ──────

def _tab_labels(screen):
    """The bracketed tab bar labels painted on the top row ([] when no bar is shown)."""
    return re.findall(r"\[[^\]]*\]", screen.split("\n")[0])


def _settle(tui, quiet=0.4, timeout=10.0):
    """Wait until the painted screen has been unchanged for `quiet` seconds (bounded)."""
    deadline = time.monotonic() + timeout
    previous, since = None, time.monotonic()
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        if screen != previous:
            previous, since = screen, now
        elif now - since >= quiet:
            return screen
        assert now < deadline, f"screen never settled:\n{screen}"


def _on_chat(tui):
    """Real Chat focus: after settling, one separate Esc only if the cursor is visible."""
    _settle(tui)
    if not tui._screen.cursor.hidden:
        tui.send(ESC)
    tui.wait_until(lambda screen: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=10)


def _on_input(tui):
    """Real Input focus: after settling, one `i` from observed Chat focus, then a visible cursor."""
    _settle(tui)
    if tui._screen.cursor.hidden:
        tui.send(Chat.FOCUS_INPUT)
    tui.wait_until(lambda screen: not tui._screen.cursor.hidden, "Input focus (cursor visible)", timeout=10)
    _settle(tui)


def _stage_rows(screen):
    """Normalized rows strictly above the status row (and mission strip), below any tab bar."""
    lines = screen.split("\n")
    top = harness.composer_top(lines)
    if not top:
        return ()
    end = top - 1 - (1 if harness.strip_row(screen) else 0)
    return rows("\n".join(lines[:end]))


def _composer_rows(screen):
    lines = screen.split("\n")
    top = harness.composer_top(lines)
    if not top:
        return ()
    bottom = max(i for i, line in enumerate(lines) if line.strip().startswith("└"))
    return rows("\n".join(lines[top + 1:bottom]))


def _absent(screen, texts):
    return not any(text in row for row in _stage_rows(screen) for text in texts)


def _shows(screen, mine, others):
    stage = _stage_rows(screen)
    return (all(text in stage for text in mine)
            and not any(text in row for row in stage for text in others)
            and "Ready" in harness.status_row(screen))


def _close_tab_via_palette(tui):
    """The existing Ctrl+P close-tab route, with structural waits only."""
    tui.send(CTRL_P)
    tui.wait_until(lambda screen: "Command Palette" in screen, "the command palette", timeout=10)
    for char in "close tab":
        tui.send(char)
    tui.wait_until(lambda screen: "close tab" in screen, "the close tab query", timeout=10)
    tui.send(ENTER)
    tui.wait_until(lambda screen: "Command Palette" not in screen, "the palette closed", timeout=10)


def test_scene_tab_switching_and_close_preserve_the_selected_transcript(tmp_path, monkeypatch):
    home = tmp_path / "home"
    workspace = tmp_path / "workspace"
    home.mkdir()
    workspace.mkdir()
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    # Do not copy a checkout .env or forward ambient provider configuration.
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})

    user_one, reply_one = "tab-one question", "tab-one answer"
    user_two, reply_two = "tab-two question", "tab-two answer"
    mine_one, mine_two = (user_one, reply_one), (user_two, reply_two)
    persona = "scene-tabs"
    scene = tmp_path / "tabs-scene.json"
    scene.write_text(json.dumps({
        "scene": "tab-switch-close",
        "personas": {persona: {"turns": [
            {"expect": user_one, "stop_reason": "end_turn",
             "content": [{"type": "text", "text": reply_one}],
             "usage": {"input_tokens": 5, "output_tokens": 3}},
            {"expect": user_two, "stop_reason": "end_turn",
             "content": [{"type": "text", "text": reply_two}],
             "usage": {"input_tokens": 7, "output_tokens": 3}},
        ]}},
    }), encoding="utf-8")

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        with RustainTUI(build=False, workspace=workspace, env_overrides=stub.env(persona, home)) as tui:
            assert tui._child.getwinsize() == (24, 80)

            # Tab 1: the exact user row, the exact reply row and structural Ready.
            tui.send_message(user_one)
            tui.wait_until(lambda screen: _shows(screen, mine_one, ()),
                           "tab one's exact user and reply rows with Ready", timeout=30)
            assert _tab_labels(tui.get_screen_text()) == []

            # Ctrl+T: two distinct labels, the second a fresh tab on Welcome without tab one's rows.
            tui.send(CTRL_T)
            screen = tui.wait_until(
                lambda s: len(_tab_labels(s)) == 2 and has_row(s, "Welcome to Rustain"),
                "two tab bar labels and tab two's Welcome", timeout=15)
            first, second = _tab_labels(screen)
            assert first != second and second == "[Tab 2]", (first, second)
            assert _absent(screen, mine_one), screen

            # Plain numbered keys, in real Chat focus: back to tab one's exact transcript, then empty tab two.
            _on_chat(tui)
            tui.send("1")
            tui.wait_until(lambda s: _shows(s, mine_one, ()) and not has_row(s, "Welcome to Rustain"),
                           "tab one's exact transcript after key 1", timeout=15)
            _on_chat(tui)
            tui.send("2")
            screen = tui.wait_until(
                lambda s: has_row(s, "Welcome to Rustain") and _absent(s, mine_one),
                "tab two's empty Welcome after key 2", timeout=15)
            assert len(_tab_labels(screen)) == 2, screen

            # Tab 2: its own distinct exact user/reply.
            _on_input(tui)
            tui.send_message(user_two)
            tui.wait_until(lambda s: _shows(s, mine_two, mine_one) and not has_row(s, "Welcome to Rustain"),
                           "tab two's exact user and reply rows with Ready", timeout=30)

            # Tab 3: created empty, then closed through the Ctrl+P route.
            _on_input(tui)
            tui.send(CTRL_T)
            screen = tui.wait_until(
                lambda s: len(_tab_labels(s)) == 3 and has_row(s, "Welcome to Rustain"),
                "three tab bar labels and tab three's Welcome", timeout=15)
            assert _tab_labels(screen)[2] == "[Tab 3]", screen
            assert _absent(screen, mine_one + mine_two), screen
            _on_chat(tui)
            _close_tab_via_palette(tui)
            screen = tui.wait_until(
                lambda s: len(_tab_labels(s)) == 2 and "Tab 3" not in s and _shows(s, mine_two, mine_one),
                "tab three gone, with tab two's exact transcript active", timeout=15)
            assert "[Tab 3]" not in _tab_labels(screen), screen

            # Both populated survivors switch and render independently.
            _on_chat(tui)
            tui.send("1")
            tui.wait_until(lambda s: _shows(s, mine_one, mine_two), "tab one alone after key 1", timeout=15)
            _on_chat(tui)
            tui.send("2")
            tui.wait_until(lambda s: _shows(s, mine_two, mine_one), "tab two alone after key 2", timeout=15)


            # Close tab two: a single Tab 1, no old bar, transcript intact.
            _on_chat(tui)
            _close_tab_via_palette(tui)
            screen = tui.wait_until(
                lambda s: _tab_labels(s) == [] and "Tab 2" not in s and _shows(s, mine_one, mine_two),
                "a single tab one with no tab bar and its transcript intact", timeout=15)
            assert not has_row(screen, "Welcome to Rustain"), screen

            # The last close is refused with an attributed Info notice; transcript unchanged, input inert.
            _on_chat(tui)
            mark = tui.notification_mark()
            _close_tab_via_palette(tui)
            tui.wait_until(lambda s: harness.toast_present(s, "Only one tab open", "Info"),
                           "the Info toast 'Only one tab open'", timeout=10)
            _on_input(tui)
            tui.wait_for_notification("Only one tab open", mark, severity="Info", timeout=15)
            screen = tui.wait_until(lambda s: _shows(s, mine_one, mine_two) and _tab_labels(s) == [],
                                    "the same single-tab transcript after the refused close", timeout=15)
            marker = "inert-marker"
            for char in marker:
                tui.send(char)
            screen = tui.wait_until(lambda s: any(marker in row for row in _composer_rows(s)),
                                    "the typed marker in the composer rows", timeout=10)
            assert not any(marker in row for row in _stage_rows(screen)), screen
            assert _shows(screen, mine_one, mine_two) and _tab_labels(screen) == [], screen
            assert not has_row(screen, "Welcome to Rustain"), screen

        turns = [row for row in stub.rows() if "turn" in row]
        assert [(row["turn"], row["last_user"], row["tool_results"], row["desync"]) for row in turns] == [
            (1, user_one, 0, False), (2, user_two, 0, False),
        ], turns
        assert all(row["path"] == "/v1/messages" and row["persona"] == persona and row["stream"] is True
                   for row in turns), turns
        others = [row for row in stub.rows() if "turn" not in row]
        assert all(row.get("kind") in {"health_check", "models_dev", "discovery", "probe", "title"}
                   for row in others), others
