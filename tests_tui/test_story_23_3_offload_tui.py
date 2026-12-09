"""Story 23.3 AC6 (TUI leg) — oversized tool output offloaded through the local TUI (PTY).

The pinned binary runs a writable local TUI against a scripted loopback ``openai-compatible``
provider. The model reads a file larger than the offload threshold; the next provider request
carries a marked excerpt and a reference (not the body); the model pages the stored output with
``ReadToolOutput`` and the page equals the stored bytes at that offset. A second TUI process on
the same workspace and data root restores the session, and a new prompt pages the same
reference out of the resumed history.

Only a binary built with ``--features tool-output-offload`` (on a Linux host with Landlock)
offloads, so the test runs only when ``RUSTAIN_TUI_OFFLOAD=1`` and ``RUSTAIN_TUI_BINARY`` names
such a binary, and is skipped otherwise. With the opt-in set, a binary that does not offload fails
the first assertion.

Run:
    cargo build --features tool-output-offload
    RUSTAIN_TUI_OFFLOAD=1 RUSTAIN_TUI_BINARY=target/debug/rustain pytest tests_tui/test_story_23_3_offload_tui.py

Registered in ``tests_tui/lanes.json`` (``core``); no new test root.
"""

from __future__ import annotations

import contextlib
import json
import os
import re
import signal
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

from harness import PROTECTED_DATA_PARENT, RustainTUI

pytestmark = pytest.mark.skipif(
    os.environ.get("RUSTAIN_TUI_OFFLOAD") != "1" or not os.environ.get("RUSTAIN_TUI_BINARY", "").strip(),
    reason="SKIPPED: needs RUSTAIN_TUI_OFFLOAD=1 and RUSTAIN_TUI_BINARY = a binary built with "
    "--features tool-output-offload (the core lane's binary does not offload)",
)

MODEL = "off233-model"
KEY_ENV, KEY = "OFF233_TUI_KEY", "off233-tui-canary-credential"
FIRST, SECOND = "OFF233-PROMPT-ONE", "OFF233-PROMPT-TWO"
HANG, PLAIN = "OFF233-PROMPT-HANG", "OFF233-PROMPT-PLAIN"
DONE_PLAIN = "OFF233-ANSWER-PLAIN"
DONE_ONE, DONE_TWO = "OFF233-ANSWER-ONE", "OFF233-ANSWER-TWO"
TITLE_PROMPT = "Generate a concise title"
LINES, PAGE_AT, PAGE_LEN = 1300, 20_000, 64


def _filler(n: int) -> str:
    return f"row {n:05} lorem ipsum dolor sit amet consectetur adipiscing elit"


def _rendering() -> str:
    return "\n".join(f"{n}\t{_filler(n)}" for n in range(1, LINES + 1))


def _sse(chunks: list[dict]) -> bytes:
    return ("".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n").encode()


def _text(text: str) -> bytes:
    return _sse([
        {"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]},
        {"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}},
    ])


def _tool(call_id: str, name: str, args: dict) -> bytes:
    return _sse([
        {"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "id": call_id, "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)}}]},
            "finish_reason": "tool_calls"}]},
        {"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}},
    ])


def _handle_in(text: str) -> str:
    at = text.index("tout1-")
    return text[at:at + len("tout1-") + 32]


class Provider:
    """A scripted provider that records every turn request body."""

    def __init__(self, big_file: Path):
        self.bodies: list[dict] = []
        self._lock = threading.Lock()
        provider = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _send(self, status: int, body: bytes, content_type: str) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                path = self.path.split("?", 1)[0]
                if path in ("/v1/models", "/models"):
                    self._send(200, b'{"object":"list","data":[]}', "application/json")
                else:
                    self._send(200, b"{}", "application/json")

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                body = json.loads(raw or b"{}")
                if TITLE_PROMPT in raw.decode("utf-8", "replace"):
                    self._send(200, _text("Offload witness"), "text/event-stream")
                    return
                with provider._lock:
                    provider.bodies.append(body)
                if HANG in json.dumps(body) and body["messages"][-1]["role"] == "tool":
                    # The request that follows the interrupted turn's `Read` result never answers.
                    threading.Event().wait(300)
                    return
                self._send(200, provider.step(body, str(big_file)), "text/event-stream")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self._thread.start()

    @staticmethod
    def step(body: dict, big_file: str) -> bytes:
        last = body["messages"][-1]

        def page(handle: str) -> bytes:
            return _tool("c-page", "ReadToolOutput",
                         {"reference": handle, "offset": PAGE_AT, "length": PAGE_LEN})

        if last["role"] == "tool":
            if last["tool_call_id"] == "c-read":
                return page(_handle_in(last["content"]))
            return _text(DONE_TWO if SECOND in json.dumps(body) else DONE_ONE)
        prompt = json.dumps(last)
        if FIRST in prompt or HANG in prompt:
            return _tool("c-read", "Read", {"file_path": big_file, "limit": 100_000})
        if SECOND in prompt:
            return page(_handle_in(json.dumps(body)))
        return _text(DONE_PLAIN)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return list(self.bodies)

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self._thread.join(timeout=5)


def _tool_message(body: dict, call_id: str) -> str:
    for message in reversed(body["messages"]):
        if message["role"] == "tool" and message["tool_call_id"] == call_id:
            return message["content"]
    raise AssertionError(f"no tool message {call_id}")


def _objects(data_root: Path, ext: str) -> list[Path]:
    return [
        p for p in (data_root / "session-stores").rglob(f"*.{ext}")
        if p.parent.name == "tool-output"
    ]


@contextlib.contextmanager
def _world(tmp_path):
    """A workspace with the big file, a scripted provider, operator config and data root."""
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    big = workspace / "big.txt"
    big.write_text("\n".join(_filler(n) for n in range(1, LINES + 1)))
    provider = Provider(big)
    try:
        with tempfile.TemporaryDirectory(prefix=".rustain_offload_cfg_", dir=PROTECTED_DATA_PARENT) as cfg, \
                tempfile.TemporaryDirectory(prefix=".rustain_offload_data_", dir=PROTECTED_DATA_PARENT) as data:
            (Path(cfg) / "config.toml").write_text(
                f'model = "{MODEL}"\n\n[provider.off]\nprovider_id = "off"\n'
                f'kind = "openai-compatible"\nmodel_id = "{MODEL}"\napi_key_env = "{KEY_ENV}"\n'
                f'base_url = "{provider.url}/v1"\ncontext_window = 200000\n'
                "supports_tools = true\ndiscover_models = false\nenabled = true\n"
            )
            env = {
                "ANTHROPIC_AUTH_TOKEN": "", "ANTHROPIC_API_KEY": "", "ANTHROPIC_BASE_URL": "",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "",
                "RUSTAIN_MODELS_DEV_URL": provider.url,
                "RUSTAIN_CONFIG_DIR": cfg,
                "RUSTAIN_DATA_DIR": data,
                KEY_ENV: KEY,
                "NO_COLOR": "1", "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
            }

            def start(fresh: bool, extra_args: list[str] | None = None) -> RustainTUI:
                return RustainTUI(
                    fresh=fresh, build=False, workspace=workspace, extra_args=extra_args,
                    allowed_tools=["Read", "ReadToolOutput"], env_overrides=env, timeout=90,
                )

            yield provider, Path(data), start
    finally:
        provider.stop()


def _history_handles(data: Path) -> set[str]:
    found: set[str] = set()
    for path in (data / "session-stores").rglob("*"):
        if path.is_file() and path.parent.name != "tool-output":
            found.update(re.findall(r"tout1-[0-9a-f]{32}", path.read_text(errors="replace")))
    return found


def test_tui_offloads_an_oversized_result_pages_it_and_pages_it_again_after_restore(tmp_path):
    whole = _rendering()
    assert len(whole) > 64 * 1024
    with _world(tmp_path) as (provider, data, start):
        with start(True) as tui:
            tui.send_message(FIRST)
            assert tui.wait_for_screen(DONE_ONE, timeout=90), tui.get_screen_text()
            bodies = provider.snapshot()
            assert len(bodies) == 3, bodies
            assert "ReadToolOutput" in json.dumps(bodies[0].get("tools")), "the reader is advertised"
            excerpt = _tool_message(bodies[1], "c-read")
            assert excerpt.startswith("[output truncated"), excerpt
            assert len(excerpt) < 4096 and _filler(LINES) not in excerpt
            page = _tool_message(bodies[2], "c-page")
            assert f"bytes {PAGE_AT}..{PAGE_AT + PAGE_LEN} of {len(whole)}" in page, page
            assert page.endswith(whole[PAGE_AT:PAGE_AT + PAGE_LEN]), page
            assert len(_objects(data, "body")) == 1
            assert len(_objects(data, "receipt")) == 1
            assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()

        with start(False) as tui:
            tui.send_message(SECOND)
            assert tui.wait_for_screen(DONE_TWO, timeout=90), tui.get_screen_text()
            bodies = provider.snapshot()
            assert len(bodies) == 5, bodies
            page = _tool_message(bodies[4], "c-page")
            assert page.endswith(whole[PAGE_AT:PAGE_AT + PAGE_LEN]), page
            assert len(_objects(data, "body")) == 1, "the object survived the restart"


def test_tui_an_interrupted_turn_leaves_no_object_the_history_does_not_carry_after_the_next_turn(
    tmp_path,
):
    with _world(tmp_path) as (provider, data, start):
        with start(True) as tui:
            tui.send_message(HANG)
            # The provider holds the follow-up request open: the Read result is published.
            assert tui.wait_until(lambda _screen: len(provider.snapshot()) >= 2, "follow-up request", 60)
            assert len(_objects(data, "body")) == 1, "the published object exists"
            sessions = [i for i in tui.session_ids() if not i.startswith(".")]
            assert len(sessions) == 1, sessions
            tui.child.kill(signal.SIGKILL)

        with start(False, ["--session", sessions[0]]) as tui:
            tui.send_message(PLAIN)
            assert tui.wait_for_screen(DONE_PLAIN, timeout=90), tui.get_screen_text()
            handles = _history_handles(data)
            assert len(_objects(data, "body")) == len(handles), handles
            assert len(_objects(data, "receipt")) == len(handles), handles
