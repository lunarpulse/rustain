"""Story 23.6 Verification item 1 — provider failover through the local TUI (PTY).

The pinned binary runs a writable local TUI whose operator-owned user config
carries two ``openai-compatible`` provider entries and one ``[failover]`` route
``aprimary/model-a -> bbackup/model-b``. Each entry points at its own recording
loopback listener (127.0.0.1 only, no hosted credential); each entry reads a
distinct non-secret canary credential from its own environment variable.

What is asserted is what the binary sent and rendered, never a decision made by
a mock: the request log of EVERY listener (count, global order, model, the one
credential each listener may see, the replayed prompt marker), and the rendered
terminal (vt100 parser, pyte): the Notification Log row, the answer, and the
absence of credential or provider-body canaries.

* ``test_eligible_failure_switches_once_and_the_answer_renders_once`` — positive
  control: A answers 503 (an eligible, settled, uncommitted failure), B answers.
  One ``Provider switch`` notice (a Warning row in the Notification Log, never
  inside the assistant answer), the final answer rendered once, one turn request
  at A then one at B, no ``Provider failover stopped`` notice.
* ``test_exhausted_candidates_show_one_body_free_stop_notice`` — negative
  control: A and B both answer 503. Exactly one ``Provider failover stopped``
  notice, no answer, one turn request at each listener (no third attempt, no
  replay), and neither provider's error body on the screen or in the log.

Run:
    pytest tests_tui/test_story_23_6_provider_failover_tui.py -m "not requires_api"

Registered in ``tests_tui/lanes.json`` (``core``); no new test root.
"""

from __future__ import annotations

import itertools
import json
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

from harness import RustainTUI, notification_log_rows

PRIMARY_ID, BACKUP_ID = "aprimary", "bbackup"  # the active entry is the first enabled in id order
MODEL_A, MODEL_B = "model-a", "model-b"
KEY_A_ENV, KEY_B_ENV = "FAILOVER_TUI_KEY_A", "FAILOVER_TUI_KEY_B"
KEY_A, KEY_B = "canary-cred-A-7f3a91", "canary-cred-B-2c8e55"
BODY_A, BODY_B = "UPSTREAM-BODY-A-canary-91d0", "UPSTREAM-BODY-B-canary-4be7"
ANSWER = "ANSWER-FROM-B-canary-6a12"
PROMPT = "failover witness PROMPT-MARKER-c05e"
SWITCH = "Provider switch"
STOP = "Provider failover stopped"
TITLE_PROMPT = "Generate a concise title"
HIST_START, HIST_END = "HIST-START-canary-0d77", "HIST-END-canary-93ab"

_ORDER = itertools.count(1)
_ORDER_LOCK = threading.Lock()


def _next_order() -> int:
    with _ORDER_LOCK:
        return next(_ORDER)


# ── Recording loopback listeners ─────────────────────────────────────────────


def _openai_sse(text: str) -> bytes:
    def frame(choices, extra=None):
        payload = {
            "id": "failover-witness",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "scripted",
            "choices": choices,
        }
        payload.update(extra or {})
        return f"data: {json.dumps(payload)}\n\n".encode()

    return (
        frame([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": None}])
        + frame([{"index": 0, "delta": {"content": text}, "finish_reason": None}])
        + frame([{"index": 0, "delta": {}, "finish_reason": "stop"}])
        + frame([], {"usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}})
        + b"data: [DONE]\n\n"
    )


def _last_user_text(body: dict) -> str:
    for message in reversed(body.get("messages") or []):
        if isinstance(message, dict) and message.get("role") == "user":
            content = message.get("content")
            if isinstance(content, str):
                return content
            if isinstance(content, list):
                return "\n".join(
                    part["text"] for part in content
                    if isinstance(part, dict) and isinstance(part.get("text"), str)
                )
    return ""


class Listener:
    """One scripted provider. ``mode`` is ``"answer"`` or ``"fail503"``.

    Every request is recorded with a global sequence number, so order across
    listeners is an observation. The one-shot title call the TUI makes after a
    first turn is recognised by its fixed system prompt, answered ``200`` and
    recorded ``kind="title"`` so it never counts as a turn request.
    """

    def __init__(self, name: str, mode: str, answer: str, error_body: str):
        self.name, self.mode, self.answer, self.error_body = name, mode, answer, error_body
        self.gate: threading.Event | None = None
        self.rows: list[dict] = []
        self._lock = threading.Lock()
        listener = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):  # silence stderr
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
                listener._record(self, path, "GET", None)
                if path in ("/v1/models", "/models"):
                    self._send(200, b'{"object":"list","data":[]}', "application/json")
                elif path == "/api.json":
                    self._send(200, b"{}", "application/json")
                else:
                    self._send(404, b"{}", "application/json")

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                try:
                    body = json.loads(raw or b"{}")
                except ValueError:
                    body = {}
                path = self.path.split("?", 1)[0]
                title = TITLE_PROMPT in raw.decode("utf-8", "replace")
                kind = "title" if title else "turn"
                listener._record(self, path, "POST", body, kind=kind, raw_text=raw.decode("utf-8", "replace"))
                if path != "/v1/chat/completions":
                    self._send(404, b"{}", "application/json")
                elif title:
                    self._send(200, _openai_sse("Failover witness"), "text/event-stream")
                elif listener.mode == "fail503":
                    payload = json.dumps({"error": {"message": listener.error_body}}).encode()
                    self._send(503, payload, "application/json")
                else:
                    if listener.gate is not None:
                        listener.gate.wait(30)
                    self._send(200, _openai_sse(listener.answer), "text/event-stream")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def _record(self, handler, path: str, method: str, body, kind: str = "probe", raw_text: str = "") -> None:
        row = {
            "seq": _next_order(),
            "listener": self.name,
            "method": method,
            "path": path,
            "kind": kind,
            "auth": handler.headers.get("Authorization"),
            "model": (body or {}).get("model"),
            "last_user": _last_user_text(body or {}),
            "n_messages": len((body or {}).get("messages") or []),
            "body_chars": len(raw_text),
            "raw": raw_text,
        }
        with self._lock:
            self.rows.append(row)

    def start(self) -> "Listener":
        self._thread.start()
        return self

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self._thread.join(timeout=5)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return list(self.rows)

    def turns(self) -> list[dict]:
        return [r for r in self.snapshot() if r["kind"] == "turn"]


# ── Fixtures and helpers ─────────────────────────────────────────────────────


@pytest.fixture
def make_listener():
    made: list[Listener] = []

    def factory(*args) -> Listener:
        listener = Listener(*args).start()
        made.append(listener)
        return listener

    yield factory
    for listener in made:
        listener.stop()


@pytest.fixture
def operator_config_dir():
    """The operator-owned user-config directory, outside the workspace and /tmp.

    ``[failover]`` is read only from operator-owned layers; a config file under
    the workspace or a temp dir is untrusted (`config.rs` exposure roots), so
    this lives under the runner's home like the harness's protected data root.
    """
    with tempfile.TemporaryDirectory(prefix=".rustain_failover_cfg_", dir=Path.home()) as root:
        yield Path(root)


@pytest.fixture
def scratch_home(tmp_path) -> Path:
    home = tmp_path / "home"
    home.mkdir()
    return home


@pytest.fixture
def workspace(tmp_path) -> Path:
    ws = tmp_path / "workspace"
    ws.mkdir()
    return ws


def _answer_record(tui: RustainTUI) -> str:
    """Text of the persisted session file that holds B's answer ('' if none yet)."""
    root = tui.sessions_dir()
    if root is None or not root.exists():
        return ""
    for path in sorted(root.rglob("*")):
        if path.is_file():
            text = path.read_text(encoding="utf-8", errors="replace")
            if ANSWER in text:
                return text
    return ""


def _write_operator_config(
    config_dir: Path, a: Listener, b: Listener, window_a: int = 131072, window_b: int = 131072
) -> None:
    def entry(pid: str, model: str, key_env: str, listener: Listener, window: int) -> str:
        return (
            f"[provider.{pid}]\n"
            f'provider_id = "{pid}"\n'
            'kind = "openai-compatible"\n'
            f'model_id = "{model}"\n'
            f'api_key_env = "{key_env}"\n'
            f'base_url = "{listener.url}/v1"\n'
            f"context_window = {window}\n"
            "supports_tools = true\n"
            "discover_models = false\n"
            "enabled = true\n\n"
        )

    (config_dir / "config.toml").write_text(
        f'model = "{MODEL_A}"\n\n'
        + entry(PRIMARY_ID, MODEL_A, KEY_A_ENV, a, window_a)
        + entry(BACKUP_ID, MODEL_B, KEY_B_ENV, b, window_b)
        + "[[failover.routes]]\n"
        + f'provider = "{PRIMARY_ID}"\n'
        + f'model = "{MODEL_A}"\n'
        + f'alternatives = [{{ provider = "{BACKUP_ID}", model = "{MODEL_B}" }}]\n'
    )


def _env(a: Listener, config_dir: Path, home: Path) -> dict[str, str]:
    return {
        "ANTHROPIC_AUTH_TOKEN": "",
        "ANTHROPIC_API_KEY": "",
        "ANTHROPIC_BASE_URL": "",
        "ANTHROPIC_DEFAULT_SONNET_MODEL": "",
        "RUSTAIN_MODELS_DEV_URL": a.url,
        "RUSTAIN_CONFIG_DIR": str(config_dir),
        KEY_A_ENV: KEY_A,
        KEY_B_ENV: KEY_B,
        "HOME": str(home),
        "NO_COLOR": "1",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
    }


def _wait_for(predicate, timeout: float = 30.0, interval: float = 0.25):
    deadline = time.monotonic() + timeout
    value = predicate()
    while not value and time.monotonic() < deadline:
        time.sleep(interval)
        value = predicate()
    return value


def _log_rows_containing(tui: RustainTUI, text: str) -> tuple[list[str], str]:
    """Open the Notification Log, return (rows holding ``text``, their first full detail).

    Closes the log again. The detail is the whole wrapped message, so a clipped
    list row cannot hide the text under test.
    """
    screen = tui.open_notification_log()
    rows = [row for row in notification_log_rows(screen) if text in row]
    detail = tui.read_notification_detail(text) if rows else ""
    tui.close_notification_log()
    return rows, detail


def _assert_no_canary(tui: RustainTUI, *canaries: str) -> None:
    screen = tui.get_screen_text()
    log = (tui.wp / "rustain.log")
    log_text = log.read_text(encoding="utf-8", errors="replace") if log.exists() else ""
    for canary in canaries:
        assert canary not in screen, f"{canary!r} on the rendered screen:\n{screen}"
        assert canary not in log_text, f"{canary!r} in the runtime log"


def _assert_listener_hygiene(a: Listener, b: Listener) -> None:
    """Each listener saw only its own credential and only known paths."""
    for listener, own, other in ((a, KEY_A, KEY_B), (b, KEY_B, KEY_A)):
        for row in listener.snapshot():
            assert row["kind"] != "probe" or row["method"] == "GET", row
            assert row["path"] in {"/v1/models", "/models", "/api.json", "/v1/chat/completions"}, row
            auth = row["auth"] or ""
            assert other not in auth, f"{listener.name} received the other listener's credential: {row}"
        for row in listener.turns():
            assert row["auth"] == f"Bearer {own}", f"{listener.name} turn without its own credential: {row}"


def _start_tui(workspace: Path, a: Listener, config_dir: Path, home: Path) -> RustainTUI:
    return RustainTUI(
        fresh=True,
        build=False,
        workspace=workspace,
        allowed_tools=[],
        env_overrides=_env(a, config_dir, home),
        timeout=60,
    )


# ── Verification 1: front-door witness, local TUI ────────────────────────────


def test_eligible_failure_switches_once_and_the_answer_renders_once(
    make_listener, operator_config_dir, scratch_home, workspace
):
    """A answers an eligible 503, B answers: one switch notice, one answer."""
    a = make_listener("A", "fail503", "", BODY_A)
    b = make_listener("B", "answer", ANSWER, BODY_B)
    _write_operator_config(operator_config_dir, a, b)

    with _start_tui(workspace, a, operator_config_dir, scratch_home) as tui:
        (workspace / ".env").unlink(missing_ok=True)
        mark = tui.notification_mark()
        gate = b.gate = threading.Event()
        tui.send_message(PROMPT)

        # The switch is announced on admission of B, before B's answer exists:
        # B's listener holds its reply until the notice row is seen.
        assert _wait_for(lambda: b.turns(), timeout=60), b.snapshot()
        tui.wait_for_notification(SWITCH, mark, severity="Warning", timeout=30)
        assert ANSWER not in tui.get_screen_text()
        gate.set()
        assert tui.wait_for_screen(ANSWER, timeout=60), tui.get_screen_text()
        assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()

        # Ordered requests at EVERY listener: exactly one turn request each,
        # A strictly before B, the right model at each, the same prompt replayed.
        a_turns, b_turns = a.turns(), b.turns()
        assert len(a_turns) == 1, a.snapshot()
        assert len(b_turns) == 1, b.snapshot()
        assert a_turns[0]["seq"] < b_turns[0]["seq"], (a_turns, b_turns)
        assert a_turns[0]["model"] == MODEL_A, a_turns
        assert b_turns[0]["model"] == MODEL_B, b_turns
        assert PROMPT in a_turns[0]["last_user"], a_turns
        assert PROMPT in b_turns[0]["last_user"], b_turns
        _assert_listener_hygiene(a, b)

        # The switch is a notice: exactly one row, naming old and new target,
        # body-free, and no stop notice.
        rows, detail = _log_rows_containing(tui, SWITCH)
        assert len(rows) == 1, rows
        assert rows[0].startswith("Warning"), rows
        assert f"{PRIMARY_ID}/{MODEL_A}" in detail and f"{BACKUP_ID}/{MODEL_B}" in detail, detail
        assert "service unavailable" in detail, detail
        assert BODY_A not in detail and ANSWER not in detail, detail
        stops, _ = _log_rows_containing(tui, STOP)
        assert stops == [], stops

        # The answer is rendered once, and the notice is not inside it.
        screen = tui.get_screen_text()
        assert screen.count(ANSWER) == 1, screen
        for line in screen.splitlines():
            if ANSWER in line:
                assert "Provider" not in line and SWITCH not in line, line
        assert screen.count(SWITCH) <= 1, screen  # at most the one toast of the one notice
        tui.assert_screen_not_contains("Stream disconnected")
        tui.assert_screen_not_contains(STOP)

        _assert_no_canary(tui, KEY_A, KEY_B, BODY_A)

        # The persisted conversation names the answering model (B), not A's.
        record = _wait_for(lambda: _answer_record(tui), timeout=20)
        assert record, "no persisted session record holds the answer"
        assert MODEL_B in record, "persisted turn does not name the answering model"
        assert KEY_A not in record and KEY_B not in record

        # No late replacement request appears after the turn settled.
        settled = (len(a.turns()), len(b.turns()))
        assert not _wait_for(lambda: (len(a.turns()), len(b.turns())) != settled, timeout=1.0)


def test_exhausted_candidates_show_one_body_free_stop_notice(
    make_listener, operator_config_dir, scratch_home, workspace
):
    """A and B both answer 503: one stop notice, one request each, no leak."""
    a = make_listener("A", "fail503", "", BODY_A)
    b = make_listener("B", "fail503", "", BODY_B)
    _write_operator_config(operator_config_dir, a, b)

    with _start_tui(workspace, a, operator_config_dir, scratch_home) as tui:
        (workspace / ".env").unlink(missing_ok=True)
        mark = tui.notification_mark()
        tui.send_message(PROMPT)

        tui.wait_for_notification(STOP, mark, severity="Error", timeout=60)
        assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()

        # One request per listener, in order: no third attempt, no replay of A.
        a_turns, b_turns = a.turns(), b.turns()
        assert len(a_turns) == 1, a.snapshot()
        assert len(b_turns) == 1, b.snapshot()
        assert a_turns[0]["seq"] < b_turns[0]["seq"], (a_turns, b_turns)
        assert a_turns[0]["model"] == MODEL_A and b_turns[0]["model"] == MODEL_B
        _assert_listener_hygiene(a, b)

        rows, detail = _log_rows_containing(tui, STOP)
        assert len(rows) == 1, rows
        assert rows[0].startswith("Error"), rows
        assert "all 2 permitted candidates failed" in detail, detail
        assert f"{BACKUP_ID}/{MODEL_B}" in detail and "service unavailable" in detail, detail
        assert BODY_A not in detail and BODY_B not in detail, detail
        # B was admitted before it failed: exactly one switch notice, one stop notice.
        switches, _ = _log_rows_containing(tui, SWITCH)
        assert len(switches) == 1, switches

        screen = tui.get_screen_text()
        assert screen.count(STOP) <= 1, screen
        assert ANSWER not in screen, screen
        _assert_no_canary(tui, KEY_A, KEY_B, BODY_A, BODY_B)

        settled = (len(a.turns()), len(b.turns()))
        assert not _wait_for(lambda: (len(a.turns()), len(b.turns())) != settled, timeout=1.0)


def test_smaller_backup_window_bounds_the_replacement_not_the_primary_history(
    make_listener, operator_config_dir, scratch_home, workspace
):
    """A (large window) answers turn 1 with a long reply, then 503s turn 2; B (small
    window) answers. A's turn-2 request keeps the long history it was assembled
    with for A's own window; B's request is assembled smaller (fewer history
    items). Message count and body size are captured at both listeners.

    The skill-catalog entry count is not observable through the listener without
    a catalog fixture; only history inclusion and request size are asserted.
    """
    long_answer = HIST_START + (" filler-word" * 4000) + HIST_END  # ~48k chars, ~12k tokens
    a = make_listener("A", "answer", long_answer, BODY_A)
    b = make_listener("B", "answer", ANSWER, BODY_B)
    _write_operator_config(operator_config_dir, a, b, window_a=200000, window_b=8192)

    with _start_tui(workspace, a, operator_config_dir, scratch_home) as tui:
        (workspace / ".env").unlink(missing_ok=True)
        tui.send_message("first turn")
        assert tui.wait_for_screen(HIST_END, timeout=60), tui.get_screen_text()
        assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()
        assert len(a.turns()) == 1 and not b.turns(), (a.snapshot(), b.snapshot())

        a.mode = "fail503"
        mark = tui.notification_mark()
        tui.send_message(PROMPT)
        assert _wait_for(lambda: b.turns(), timeout=60), b.snapshot()
        tui.wait_for_notification(SWITCH, mark, severity="Warning", timeout=30)
        # The long history scrolls the answer off the 24-row view: the answer is
        # evidenced by the persisted session, not the visible screen.
        assert _wait_for(lambda: _answer_record(tui), timeout=60), "answer never persisted"
        assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()

        a_turns, b_turns = a.turns(), b.turns()
        assert len(a_turns) == 2 and len(b_turns) == 1, (a.snapshot(), b.snapshot())
        a_second, b_only = a_turns[1], b_turns[0]
        assert a_second["seq"] < b_only["seq"], (a_second, b_only)
        assert PROMPT in a_second["last_user"] and PROMPT in b_only["last_user"]
        # A's primary request was assembled for A's own window: it keeps the history.
        assert HIST_START in a_second["raw"] and HIST_END in a_second["raw"], a_second["n_messages"]
        assert a_second["n_messages"] >= 3, a_second["n_messages"]
        # B's request was assembled for the smaller window: fewer messages or fewer bytes.
        assert b_only["body_chars"] < a_second["body_chars"], (b_only["body_chars"], a_second["body_chars"])
        assert b_only["n_messages"] <= a_second["n_messages"]
        assert b_only["body_chars"] // 4 <= 8192, b_only["body_chars"]
        _assert_listener_hygiene(a, b)
        _assert_no_canary(tui, KEY_A, KEY_B)
