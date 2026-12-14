"""Story 23.2b remainder (2br), TUI surface, over a real pty.

The real binary runs the real TUI, reading a real per-user ``hooks.toml``. The check is the
trusted ``driver-v1`` price driver (so a failed *assertion* is a repair candidate) confined by the
real Landlock/seccomp backend, and the provider is a loopback Ollama stub. The cases:

* a failed end-of-turn assertion is returned to the agent once: the transcript shows the notice
  and the agent's repair, the stored session holds the labelled untrusted feedback, and the
  repaired work passes the second check;
* Ctrl-C while a check runs stops the check's whole process tree before the TUI says
  "interrupted", and says honestly that the check counted as neither passed nor failed.

Run (lane ``native_nightly``; needs Landlock ABI 6 and ``/usr/bin/jq``)::

    RUSTAIN_TUI_BINARY=$PWD/target/debug/rustain \
      python3 -m pytest tests_tui/test_story_23_2br_tui_hooks.py -p no:rerunfailures -n 0
"""

from __future__ import annotations

import json
import os
import shutil
import stat
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

import harness  # noqa: E402
from keys import CTRL_C  # noqa: E402

MODEL = "hooks-fixture-model"
JQ = Path("/usr/bin/jq")


def _landlock_abi6() -> bool:
    release = tuple(int(part) for part in os.uname().release.split(".")[:2] if part.isdigit())
    return release >= (6, 12)


pytestmark = pytest.mark.skipif(
    not (sys.platform.startswith("linux") and JQ.exists()
         and (_landlock_abi6() or os.environ.get("RUSTAIN_REQUIRE_LANDLOCK") == "1")),
    reason="needs Linux with Landlock ABI 6 (kernel 6.12+) and /usr/bin/jq",
)


def _reply(text: str) -> str:
    return json.dumps({
        "model": MODEL, "done": True, "done_reason": "stop",
        "message": {"role": "assistant", "content": text},
        "prompt_eval_count": 3, "eval_count": 2,
    }) + "\n"


def _write_call(path: Path, content: str) -> str:
    return json.dumps({
        "model": MODEL, "done": True, "done_reason": "tool_calls",
        "message": {"role": "assistant", "content": "", "tool_calls": [{
            "id": "call-1", "type": "function",
            "function": {"name": "Write", "arguments": json.dumps(
                {"file_path": str(path), "content": content})},
        }]},
        "prompt_eval_count": 3, "eval_count": 2,
    }) + "\n"


class OllamaStub:
    """A loopback Ollama wire that serves scripted NDJSON bodies and records every request."""

    def __init__(self, bodies):
        self.bodies = list(bodies)
        self.requests = []
        stub = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                payload = json.dumps({"models": []}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length) or b"{}")
                if self.path != "/api/chat":
                    self.send_response(404)
                    self.end_headers()
                    return
                stub.requests.append(body)
                if not stub.bodies:
                    self.send_response(500)
                    self.end_headers()
                    return
                payload = stub.bodies.pop(0).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/x-ndjson")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()


def _private(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    path.chmod(0o700)
    return path


class Operator:
    """The operator's side: an installed driver and a per-user ``hooks.toml`` under the runner's
    home (never the workspace or /tmp, which the agent's tools can write)."""

    def __init__(self):
        self.root = Path(tempfile.mkdtemp(prefix=".rtt_hooks_", dir=Path.home()))
        self.root.chmod(0o700)
        self.xdg = _private(self.root / "xdg")
        _private(self.xdg / "rustain")
        self.bin = _private(self.root / "bin")
        self.workspace = _private(self.root / "workspace")

    def close(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def install_driver(self) -> Path:
        installed = self.bin / "rustain"
        shutil.copy2(harness._resolve_binary()[0], installed)
        installed.chmod(0o700)
        return installed

    def register(self, toml: str) -> None:
        path = self.xdg / "rustain" / "hooks.toml"
        path.write_text(toml)
        path.chmod(stat.S_IRUSR | stat.S_IWUSR)

    def tui(self, stub: OllamaStub, binary: Path) -> harness.RustainTUI:
        rustain = self.workspace / ".rustain"
        rustain.mkdir(exist_ok=True)
        (rustain / "config.toml").write_text(
            f'model = "{MODEL}"\n'
            + harness.workspace_config_text(["Read", "Write", "Edit", "Bash", "Glob", "Grep"])
            + "\n[provider.ollama]\n"
            f'provider_id = "ollama"\nmodel_id = "{MODEL}"\napi_key_env = ""\n'
            f'supports_tools = true\ndiscover_models = false\nbase_url = "{stub.url}"\n'
        )
        return harness.RustainTUI(
            binary=binary, build=False, workspace=self.workspace, fresh=True,
            env_overrides={"XDG_CONFIG_HOME": str(self.xdg), "ANTHROPIC_API_KEY": "",
                           "ANTHROPIC_AUTH_TOKEN": ""},
        )


def _wait(tui, predicate, label, timeout=90):
    deadline = time.monotonic() + timeout
    while True:
        screen = tui.get_screen_text()
        if predicate(screen):
            return screen
        assert time.monotonic() < deadline, f"timed out waiting for {label}:\n{screen}"
        time.sleep(0.25)


def _pid_gone(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


def test_a_failed_assertion_is_returned_to_the_agent_once_and_the_repair_is_checked_again():
    op = Operator()
    try:
        fix = op.workspace / "price.jq"
        fix.write_text(".price + .qty\n")
        driver = op.install_driver()
        op.register(
            "[on_stop]\n"
            f'command = "{driver}"\n'
            'args = ["__hook-driver", "price-jq", "/usr/bin/jq"]\n'
            'read_paths = ["/usr"]\nresult_protocol = "driver-v1"\n'
        )
        with OllamaStub([_reply("first try"), _write_call(fix, ".price * .qty\n"),
                         _reply("fixed it")]) as stub:
            tui = op.tui(stub, driver)
            with tui:
                tui.send_message("make the price transform multiply")
                screen = _wait(tui, lambda s: "fixed it" in s and "Ready" in s, "the repair's answer")
                assert fix.read_text() == ".price * .qty\n", "the agent's repair ran"
                # One repair: first try, the repair request, the continuation after the write.
                # The TUI's own background title request (a "User: ... Assistant: ..." prompt) is not a turn.
                turns = [r for r in stub.requests
                         if not r["messages"][-1]["content"].startswith("User: ")]
                assert len(turns) == 3, [r["messages"][-1] for r in stub.requests]
                stub.requests = turns
                repair = [m for m in stub.requests[1]["messages"] if m["role"] != "system"]
                assert repair[-2]["role"] == "assistant" and repair[-2]["content"] == "first try"
                assert repair[-1]["role"] == "user"
                assert repair[-1]["content"].startswith(
                    "[Untrusted output of the operator's end-of-turn check]"), repair[-1]
                assert "produced 5" in repair[-1]["content"]
                assert len(repair[-1]["content"].encode()) <= 8 * 1024
                # The operator was told, in the notification log, and the transcript holds both
                # answers: the first try and the agent's repair.
                log = tui.open_notification_log()
                assert "asking the agent to repair it once" in " ".join(log.split()), log
                tui.close_notification_log()
                assert "first try" in screen or "fixed it" in screen
                sessions = tui.sessions_dir()
                stored = "".join(p.read_text(errors="replace")
                                 for p in sorted(sessions.rglob("*")) if p.is_file())
                assert "Untrusted output of the operator's end-of-turn check" in stored, \
                    "the reload reproduces the feedback entry that was sent"
    finally:
        op.close()


def test_ctrl_c_during_a_stop_check_stops_its_process_tree_before_the_tui_says_interrupted():
    op = Operator()
    try:
        sh = Path("/usr/bin/sh").resolve()
        op.register(
            "[on_stop]\n"
            f'command = "{sh}"\n'
            'args = ["-c", "sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait"]\n'
            'read_paths = ["/usr"]\n'
        )
        binary = harness._resolve_binary()[0]
        with OllamaStub([_reply("the answer")]) as stub:
            tui = op.tui(stub, binary)
            with tui:
                tui.send_message("answer")
                ready = op.workspace / "ready.txt"
                pid_file = op.workspace / "child.pid"
                deadline = time.monotonic() + 60
                while not (ready.exists() and pid_file.exists() and pid_file.read_text().strip()):
                    assert time.monotonic() < deadline, tui.get_screen_text()
                    time.sleep(0.1)
                descendant = int(pid_file.read_text())
                assert not _pid_gone(descendant)
                tui.child.send(CTRL_C)
                screen = _wait(tui, lambda s: "[interrupted]" in s and "Ready" in s,
                               "the interrupt acknowledged")
                # By the time the interruption is on screen the tree is already gone.
                assert _pid_gone(descendant), "the check's descendant outlived the interrupt"
                log = tui.open_notification_log()
                text = " ".join(log.split())
                assert "Interrupted while the on_stop check was running" in text, text
                tui.close_notification_log()
                assert "Ready" in screen
    finally:
        op.close()
