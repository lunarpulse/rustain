"""Exercise checkpoint rewind against real tool writes and an external edit."""

import base64
import hashlib
import json
from pathlib import Path

import harness
from decision_frame_helpers import rows, wait_frame
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import ESC, Chat


# ── Hermetic scene proof: durable first-user rewind ─────────────────────────

def _tool_write(name, content):
    return {"type": "tool_use", "name": "Write", "input": {"file_path": name, "content": content}}


def _found(tui, *names):
    """Files named ``names`` in this run's protected external session store (none until it is published)."""
    sessions = tui.sessions_dir()
    return [] if sessions is None else [path for name in names for path in sessions.rglob(name)]


def _persisted_messages(tui):
    """The durable transcript: the directory-layout conversation, else the flat one."""
    found = _found(tui, "conversation.json") or _found(tui, "*.meta.json")
    assert len(found) == 1, found
    return json.loads(found[0].read_text(encoding="utf-8"))["messages"]


def _persisted_tail(tui):
    """The last persisted message's content, or None while the transcript is not (yet) one readable file."""
    try:
        return _persisted_messages(tui)[-1]["content"]
    except (AssertionError, ValueError, OSError):
        return None


def _checkpoint_dirs(tui):
    return [path.parent for path in _found(tui, "checkpoints.json")]


def test_scene_rewind_restores_and_conflict_preserves_external_bytes(tmp_path, monkeypatch):
    home = tmp_path / "home"
    workspace = tmp_path / "workspace"
    home.mkdir()
    workspace.mkdir()
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    # Do not copy a checkout .env or forward ambient provider configuration.
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})

    changed, created, conflict = workspace / "a.txt", workspace / "b.txt", workspace / "c.txt"
    original_a, original_c = b"original A\n", b"original C\n"
    tool_a, tool_b, tool_c = b"tool A\n", b"tool B\n", b"tool C\n"
    external_c = b"external edit\n"
    changed.write_bytes(original_a)
    conflict.write_bytes(original_c)
    assert not created.exists()

    first_text, second_text, final_text = "scene ping", "write the scene files", "scene writes complete"
    persona = "scene-rewind"
    scene = tmp_path / "rewind-scene.json"
    scene.write_text(json.dumps({
        "scene": "rewind-restore-conflict",
        "personas": {persona: {"turns": [
            {"expect": first_text, "stop_reason": "end_turn",
             "content": [{"type": "text", "text": "scene pong"}],
             "usage": {"input_tokens": 5, "output_tokens": 3}},
            {"expect": second_text, "stop_reason": "tool_use",
             "content": [_tool_write("a.txt", tool_a.decode()), _tool_write("b.txt", tool_b.decode()),
                         _tool_write("c.txt", tool_c.decode())],
             "usage": {"input_tokens": 9, "output_tokens": 30}},
            {"expect": "Successfully wrote", "stop_reason": "end_turn",
             "content": [{"type": "text", "text": final_text}],
             "usage": {"input_tokens": 20, "output_tokens": 4}},
        ]}},
    }), encoding="utf-8")

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        with RustainTUI(
            build=False, workspace=workspace, allowed_tools=["Write"],
            env_overrides=stub.env(persona, home),
        ) as tui:
            assert tui._child.getwinsize() == (24, 80)

            # A tool-free first turn is the known first user target and creates no checkpoint.
            tui.send_message(first_text)
            tui.wait_until(
                lambda screen: "scene pong" in screen and "Ready" in harness.status_row(screen),
                "the scripted first reply and ready status", timeout=30,
            )
            assert not _checkpoint_dirs(tui)
            assert not list(workspace.rglob("checkpoints.json"))  # nor a stray store inside the workspace
            assert (changed.read_bytes(), conflict.read_bytes(), created.exists()) == (original_a, original_c, False)

            # One tool-executing turn: three distinct real Write calls.
            tui.send_message(second_text)
            tui.wait_until(
                lambda screen: final_text in screen and "Ready" in harness.status_row(screen),
                "the scripted final reply after the three Write results", timeout=30,
            )
            tui.wait_until(
                lambda screen: final_text in (_persisted_tail(tui) or ""),
                "the final reply persisted", timeout=30,
            )
            assert changed.read_bytes() == tool_a
            assert created.read_bytes() == tool_b
            assert conflict.read_bytes() == tool_c

            before = _persisted_messages(tui)
            assert [(m["role"], m["content"]) for m in before[:3]] == [
                ("user", first_text), ("assistant", "scene pong"), ("user", second_text),
            ], before
            assert len(before) > 3

            # Real checkpoint and one real snapshot per Write, bound to that checkpoint.
            (session,) = _checkpoint_dirs(tui)
            entries = json.loads((session / "checkpoints.json").read_text(encoding="utf-8"))["entries"]
            assert len(entries) == 1 and entries[0]["message_index"] == 2, entries
            checkpoint = entries[0]["id"]
            snapshots = sorted(
                path for path in (session / "snapshots").iterdir() if not path.name.endswith(".tmp")
            )
            assert len(snapshots) == 3 and all(p.name.startswith(f"{checkpoint}_") for p in snapshots), snapshots
            envelopes = {}
            for path in snapshots:
                envelope = json.loads(path.read_text(encoding="utf-8"))
                envelopes[Path(envelope["path"]).name] = envelope
            assert sorted(envelopes) == ["a.txt", "b.txt", "c.txt"]
            for name, existed, original, written in (
                ("a.txt", True, original_a, tool_a),
                ("b.txt", False, b"", tool_b),
                ("c.txt", True, original_c, tool_c),
            ):
                envelope = envelopes[name]
                assert envelope["checkpoint_id"] == checkpoint and envelope["file_existed"] is existed, envelope
                assert base64.b64decode(envelope["original_content_b64"]) == original, envelope
                assert envelope["expected_current_hash"] == "sha256:" + hashlib.sha256(written).hexdigest(), envelope

            # The operator edits one tool-written file outside the product.
            conflict.write_bytes(external_c)

            # Real Chat focus, real go-top and the rewind card at the first user message.
            tui.send(ESC)
            tui.wait_until(lambda screen: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=10)
            tui.send(Chat.JUMP_TOP)
            tui.wait_until(
                lambda screen: tui._screen.cursor.hidden
                and any(first_text in line for line in screen.split("\n")[:3]),
                "the first user row at the top of Chat focus", timeout=10,
            )
            tui.send("R")
            card = rows(wait_frame(tui, "Decision: Rewind", ("[y] Rewind", "[f] Fork instead", "[n] Cancel")))
            assert "Rewind conversation to this message?" in card, card
            assert f"{len(before) - 1} messages after message 1" in card, card
            assert {"• a.txt", "• b.txt", "⚠ c.txt (modified externally)"} <= set(card), card
            # Opening the card changed nothing.
            assert (changed.read_bytes(), created.read_bytes(), conflict.read_bytes()) == (tool_a, tool_b, external_c)
            assert _persisted_messages(tui) == before

            tui.send("y")
            tui.wait_until(
                lambda screen: len(_persisted_messages(tui)) == 1,
                "the durable transcript truncated to the first user message", timeout=30,
            )
            tui.wait_until(
                lambda screen: tui.log_contains(r"rewind: reverted=3, restored=2, conflicts=1, target_msg_idx=0"),
                "the rewind outcome log", timeout=30,
            )
            tui.wait_until(
                lambda screen: "scene ping" in screen and "scene pong" not in screen
                and "Ready" in harness.status_row(screen),
                "the truncated transcript on screen", timeout=30,
            )

            assert changed.read_bytes() == original_a
            assert not created.exists()
            assert conflict.read_bytes() == external_c
            assert _persisted_messages(tui) == before[:1]
            assert json.loads((session / "checkpoints.json").read_text(encoding="utf-8"))["entries"] == []
            tui.assert_log_contains(r"rewind: file=\S*a\.txt → Restored")
            tui.assert_log_contains(r"rewind: file=\S*b\.txt → Restored")
            tui.assert_log_contains(r"rewind: file=\S*c\.txt → Conflict")

        turns = [row for row in stub.rows() if "turn" in row]
        assert [(row["turn"], row["last_user"], row["tool_results"], row["desync"]) for row in turns[:2]] == [
            (1, first_text, 0, False), (2, second_text, 0, False),
        ], turns
        assert len(turns) == 3, turns
        results = turns[2]
        assert results["turn"] == 3 and results["tool_results"] == 3 and results["desync"] is False, results
        for line in ("Successfully wrote 7 bytes to a.txt", "Successfully wrote 7 bytes to b.txt",
                     "Successfully wrote 7 bytes to c.txt"):
            assert line in results["last_user"], results
        assert all(row["path"] == "/v1/messages" and row["persona"] == persona and row["stream"] is True
                   for row in turns), turns
