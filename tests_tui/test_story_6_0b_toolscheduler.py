"""Exercise the native scheduler's real Read results, tool rows, and recovery."""

from __future__ import annotations

import hashlib
import json
import re

import harness
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import ENTER, ESC, Chat


# ── Hermetic native proof: real Read results through the real scheduler ──────


def _read_call(call_id, name):
    return {"type": "tool_use", "id": call_id, "name": "Read", "input": {"file_path": name}}


def _scene_turn(expect, stop_reason, content):
    return {"expect": expect, "stop_reason": stop_reason, "content": content,
            "usage": {"input_tokens": 5, "output_tokens": 3}}


def _reply(text):
    return [{"type": "text", "text": text}]


def _persisted_read_calls(tui):
    """Product-written tool calls keyed by the provider's call ID, or None until persisted."""
    sessions = tui.sessions_dir()
    if sessions is None or not sessions.is_dir():
        return None
    found = list(sessions.rglob("conversation.json")) or list(sessions.rglob("*.meta.json"))
    if len(found) != 1:
        return None
    try:
        messages = json.loads(found[0].read_text(encoding="utf-8"))["messages"]
    except (ValueError, KeyError, OSError):
        return None
    return {
        call["providerId"]: call
        for message in messages
        for call in (message.get("toolCalls") or [])
        if call.get("providerId")
    }


def _persisted_results(tui, call_ids):
    calls = _persisted_read_calls(tui)
    if calls is None or any(
        cid not in calls or calls[cid].get("result") is None for cid in call_ids
    ):
        return None
    return calls


def _read_rows_since(screen, prompt, reply):
    """(glyph, path) of every Read row painted between this turn's prompt and reply."""
    lines = screen.split("\n")
    start = max(i for i, line in enumerate(lines) if prompt in line)
    end = max(i for i, line in enumerate(lines) if reply in line)
    assert start < end, (prompt, reply, screen)
    rows = []
    for line in lines[start + 1:end]:
        match = re.search(r"([✓✗⊘●]) Read (\S+)", line)
        if match:
            rows.append((match.group(1), match.group(2)))
    return rows


def _inspect_first_read_output(tui, fragment):
    """Open the real Tool Inspector on the sole Read row; its Output must show `fragment`.

    Esc -> Chat focus, `g` to the oldest row, real `j` until a Read row is the selected
    tool, Enter. Every step is gated on the painted screen; nothing is slept.
    """
    selected = lambda s: any(re.search(r"▸ (?:[●✓✗⊘] )?Read ", line) for line in s.split("\n"))
    tui.send(ESC)
    tui.wait_until(lambda s: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=10)
    tui.send(Chat.JUMP_TOP)
    screen = tui.wait_until(lambda s: tui._screen.cursor.hidden, "oldest row in Chat focus", timeout=10)
    for _ in range(8):
        if selected(screen):
            break
        previous = screen
        tui.send("j")
        screen = tui.wait_until(
            lambda s: selected(s) or s != previous, "a selected Read row after j", timeout=10,
        )
    assert selected(screen), screen
    tui.send(ENTER)
    screen = tui.wait_until(
        lambda s: "Tool · Read" in s and fragment in s, "Tool Inspector Output with the Read bytes",
        timeout=15,
    )
    tui.send(ESC)
    tui.wait_until(lambda s: "Tool · " not in s and tui._screen.cursor.hidden,
                   "Inspector closed back to the Stage", timeout=10)
    tui.send("i")
    tui.wait_until(lambda s: not tui._screen.cursor.hidden and "Tool · " not in s,
                   "Input focus restored", timeout=10)
    return screen


def test_scene_scheduler_reports_exact_read_results_and_recovers(tmp_path, monkeypatch):
    """Real Read tools return exact bytes/errors to the provider; the TUI paints each and recovers.

    Replaces the six TestToolStatusChips / TestToolBatchScheduling /
    TestToolExecutionStability donors. The scene only scripts the model's calls and
    replies; every tool outcome is whatever the product's Read executor and scheduler
    produced, observed at the inbound provider request and in the product-written
    transcript.
    """
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    # Do not copy a checkout .env or forward ambient provider configuration.
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    home, workspace = tmp_path / "home", tmp_path / "workspace"
    home.mkdir()
    workspace.mkdir()

    ok, other_a, other_b = workspace / "ok.txt", workspace / "a.txt", workspace / "b.txt"
    ok.write_text("hello from 6-0b", encoding="utf-8")
    other_a.write_text("alpha content", encoding="utf-8")
    other_b.write_text("beta content", encoding="utf-8")
    assert not (workspace / "gone.txt").exists()

    ok_result = "1\thello from 6-0b"
    alpha_result, beta_result = "1\talpha content", "1\tbeta content"
    gone_error = "Tool execution failed: Failed to read 'gone.txt': file not found"
    fresh_result = "1\tfresh bytes"

    prompts = ["scene read ok file", "scene read gone file", "scene read both files",
               "scene read mixed files", "scene read fresh file"]
    # Scripted replies are only a Stage consumer check: they echo the bytes the product's
    # real Read returned (asserted independently on the wire and in the transcript).
    replies = ["one read done", "two recovered",
               "three batch: alpha content, beta content",
               "four mixed: hello from 6-0b", "five fresh: fresh bytes"]
    painted_absent = [[], [], ["hello from 6-0b"],
                      ["alpha content", "beta content"], ["hello from 6-0b"]]
    persona = "scene-read-results"
    scene = tmp_path / "read-results-scene.json"
    scene.write_text(json.dumps({
        "scene": "read-results",
        "personas": {persona: {"turns": [
            _scene_turn(prompts[0], "tool_use", [_read_call("toolu_ok", "ok.txt")]),
            _scene_turn(ok_result, "end_turn", _reply(replies[0])),
            _scene_turn(prompts[1], "tool_use", [_read_call("toolu_gone", "gone.txt")]),
            _scene_turn(gone_error, "end_turn", _reply(replies[1])),
            _scene_turn(prompts[2], "tool_use", [_read_call("toolu_a", "a.txt"),
                                                 _read_call("toolu_b", "b.txt")]),
            _scene_turn(alpha_result, "end_turn", _reply(replies[2])),
            _scene_turn(prompts[3], "tool_use", [_read_call("toolu_mix_ok", "ok.txt"),
                                                 _read_call("toolu_mix_gone", "gone.txt")]),
            _scene_turn(ok_result, "end_turn", _reply(replies[3])),
            _scene_turn(prompts[4], "tool_use", [_read_call("toolu_fresh", "ok.txt")]),
            _scene_turn(fresh_result, "end_turn", _reply(replies[4])),
        ]}},
        "request_observations": {"needles": {}, "tool_results": True},
    }), encoding="utf-8")

    def complete(tui, index, call_ids):
        """Wait for this turn's reply, structural Ready and persisted tool results; return paint."""
        screen = tui.wait_until(
            lambda s: replies[index] in s and "Ready" in harness.status_row(s),
            f"turn {index + 1} reply and Ready", timeout=30,
        )
        tui.wait_until(
            lambda s: _persisted_results(tui, call_ids) is not None,
            f"turn {index + 1} persisted Read results", timeout=30,
        )
        assert "Stream disconnected" not in screen and "interrupted" not in screen, screen
        lines = screen.split("\n")
        start = max(i for i, line in enumerate(lines) if prompts[index] in line)
        scoped = "\n".join(lines[start:])
        assert replies[index] in scoped, scoped
        for stale in painted_absent[index]:
            assert stale not in scoped, (stale, scoped)
        if index == 3:
            # The current mixed turn's own failed Read paints its tool error on one row.
            assert any("gone.txt" in line and "file not found" in line
                       for line in scoped.split("\n")), scoped
        return _read_rows_since(screen, prompts[index], replies[index])

    def assert_call(calls, call_id, name, content, is_error):
        call = calls[call_id]
        assert call["name"] == "Read" and call["input"] == {"file_path": name}, call
        assert call["result"]["content"] == content and call["result"]["isError"] is is_error, call
        assert call["status"] == ("✗ Error" if is_error else "✓ Success"), call

    with SceneStub(scene, tmp_path / "requests.jsonl") as stub:
        with RustainTUI(
            build=False, workspace=workspace, allowed_tools=["Read"],
            env_overrides=stub.env(persona, home),
        ) as tui:
            assert tui._child.getwinsize() == (24, 80)

            # 1. Ordinary Read success: the file's exact bytes, row painted ✓.
            tui.send_message(prompts[0])
            rows = complete(tui, 0, ["toolu_ok"])
            assert [g for g, _ in rows] == ["✓"] and rows[0][1].endswith("ok.txt"), rows
            calls = _persisted_results(tui, ["toolu_ok"])
            assert_call(calls, "toolu_ok", "ok.txt", ok_result, False)
            # The reply is neutral: the file bytes must come from the actual Inspector Output
            # of the real Read row (not from anything the scene scripted). This is verified
            # for the first turn only; later turns' bytes are pinned at the wire and in the
            # transcript, with their echoing replies as Stage corroboration.
            assert "hello from 6-0b" not in tui.get_screen_text()
            _inspect_first_read_output(tui, "hello from 6-0b")

            # 2. Missing path: the scheduler's own tool error, row ✗, then Ready.
            tui.send_message(prompts[1])
            rows = complete(tui, 1, ["toolu_gone"])
            assert [g for g, _ in rows] == ["✗"] and rows[0][1].endswith("gone.txt"), rows
            calls = _persisted_results(tui, ["toolu_gone"])
            assert_call(calls, "toolu_gone", "gone.txt", gone_error, True)

            # 3. Two Reads in one batch: two distinct IDs, two distinct results.
            tui.send_message(prompts[2])
            rows = complete(tui, 2, ["toolu_a", "toolu_b"])
            assert [g for g, _ in rows] == ["✓", "✓"], rows
            assert rows[0][1].endswith("a.txt") and rows[1][1].endswith("b.txt"), rows
            calls = _persisted_results(tui, ["toolu_a", "toolu_b"])
            assert_call(calls, "toolu_a", "a.txt", alpha_result, False)
            assert_call(calls, "toolu_b", "b.txt", beta_result, False)

            # 4. Mixed batch: one success and one failure, both chips and both IDs.
            tui.send_message(prompts[3])
            rows = complete(tui, 3, ["toolu_mix_ok", "toolu_mix_gone"])
            assert [g for g, _ in rows] == ["✓", "✗"], rows
            assert rows[0][1].endswith("ok.txt") and rows[1][1].endswith("gone.txt"), rows
            calls = _persisted_results(tui, ["toolu_mix_ok", "toolu_mix_gone"])
            assert_call(calls, "toolu_mix_ok", "ok.txt", ok_result, False)
            assert_call(calls, "toolu_mix_gone", "gone.txt", gone_error, True)

            # 5. Next turn after failures reads fresh bytes at the same path.
            ok.write_text("fresh bytes", encoding="utf-8")
            tui.send_message(prompts[4])
            rows = complete(tui, 4, ["toolu_fresh"])
            assert [g for g, _ in rows] == ["✓"] and rows[0][1].endswith("ok.txt"), rows
            calls = _persisted_results(tui, ["toolu_fresh"])
            assert_call(calls, "toolu_fresh", "ok.txt", fresh_result, False)
            # Earlier turns' recorded results are unchanged by the later read.
            for call_id, name, content, is_error in (
                ("toolu_ok", "ok.txt", ok_result, False),
                ("toolu_gone", "gone.txt", gone_error, True),
                ("toolu_a", "a.txt", alpha_result, False),
                ("toolu_b", "b.txt", beta_result, False),
                ("toolu_mix_ok", "ok.txt", ok_result, False),
                ("toolu_mix_gone", "gone.txt", gone_error, True),
            ):
                assert_call(calls, call_id, name, content, is_error)
            assert "Ready" in harness.status_row(tui.get_screen_text())

        requests = stub.rows()
        turns = [row for row in requests if "turn" in row]
        assert not any(row.get("kind") == "unknown" or row.get("desync") for row in requests), requests
        assert [row["turn"] for row in turns] == list(range(1, 11)), turns
        assert all(row["path"] == "/v1/messages" and row["persona"] == persona
                   and row["stream"] is True and row["desync"] is False for row in turns), turns
        assert all("Read" in row["tool_names"] for row in turns), turns
        # Even rows are the inbound provider requests carrying the product's tool results,
        # scoped to the latest user message: exact order, exact bytes/errors, no earlier turn.
        assert [row["tool_results"] for row in turns] == [0, 1, 0, 1, 0, 2, 0, 2, 0, 1], turns
        assert [turns[i]["last_user"] for i in (0, 2, 4, 6, 8)] == prompts, turns
        assert [turns[i]["last_user"] for i in (1, 3, 5, 7, 9)] == [
            ok_result,
            gone_error,
            f"{alpha_result}\n{beta_result}",
            f"{ok_result}\n{gone_error}",
            fresh_result,
        ], turns
        assert "hello from 6-0b" not in turns[9]["last_user"], turns[9]

        # Same-call pinning of ID, flag and content at every inbound request, from the
        # stub's observation of the actual decoded request (not persisted metadata).
        def observed(content, call_id, is_error):
            return {"tool_use_id": call_id, "is_error": is_error,
                    "content_sha256": hashlib.sha256(content.encode("utf-8")).hexdigest()}

        expected_results = [
            [],
            [observed(ok_result, "toolu_ok", False)],
            [],
            [observed(gone_error, "toolu_gone", True)],
            [],
            [observed(alpha_result, "toolu_a", False), observed(beta_result, "toolu_b", False)],
            [],
            [observed(ok_result, "toolu_mix_ok", False), observed(gone_error, "toolu_mix_gone", True)],
            [],
            [observed(fresh_result, "toolu_fresh", False)],
        ]
        actual_results = [
            [{"tool_use_id": r["tool_use_id"], "is_error": r.get("is_error", False),
              "content_sha256": r["content_sha256"]}
             for r in row["request_observations"]["tool_results"]]
            for row in turns
        ]
        assert actual_results == expected_results, turns
