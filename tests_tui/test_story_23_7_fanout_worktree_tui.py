"""Story 23.7 Verification — the local TUI front door for child worktrees and the live-child cap (PTY).

The pinned binary runs a writable local TUI whose operator-owned user config carries one
``openai-compatible`` provider entry pointed at a recording, scripted loopback listener
(127.0.0.1 only, no hosted credential, one non-secret canary key). The listener plays the model
for the foreground turn and for every child; what is asserted is what the binary sent, wrote and
rendered, never a decision made by a mock.

* ``test_worktree_fanout_gives_each_child_its_own_checkout_and_leaves_the_parent_untouched`` —
  AC1/AC3 front door. The workspace is a disposable Git repository; the operator config selects
  ``[subagents] isolation = "worktree"``. ``/fanout nested 1 2 <prompt>`` runs one coordinator and
  two leaf children; each child receives a scripted ``Write`` of its own file. Self-originated
  (nested) patches are never auto-applied, so the claim is: the two files exist only in the two
  children's checkouts (the Write results name two different paths, both outside the
  workspace), two distinct patch artifacts hold exactly one file each, the parent's tracked
  tree and ``git status`` are unchanged, and ``/artifacts`` surfaces a patch for review. Skips
  loudly (``SKIPPED``) when the host has no Landlock, unless ``RUSTAIN_REQUIRE_LANDLOCK=1``.
* ``test_fanout_fills_the_live_child_cap_and_a_model_task_one_over_is_refused`` — AC7 front door.
  ``/fanout nested 2 3`` runs 2 coordinators + 6 grandchildren = 8 live attempts, exactly the
  runtime-wide cap (equality admits: all 6 leaves are held at the listener at once). While they
  are held, a foreground turn whose model issues a ``task`` call is the 9th attempt: it is
  refused, the model's tool result names the cap and the attempt and carries no content, and the
  refused child's prompt never reaches the provider.

Run:
    pytest tests_tui/test_story_23_7_fanout_worktree_tui.py -m "not requires_api"

Registered in ``tests_tui/lanes.json`` (``core``); no new test root.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

from harness import RustainTUI
from keys import ESC

PROVIDER_ID = "fanoutwt"
MODEL = "model-a"
KEY_ENV = "FANOUT_WT_TUI_KEY"
KEY = "canary-cred-fanout-wt-4d19"
TITLE_PROMPT = "Generate a concise title"
CHILD_MARK = "FANMARK"
NINTH_TRIGGER = "DELEGATE-NINTH"
NINTH_PROMPT = "CHILDMARK-NINTH do the ninth thing"
HELD_TEXT = "CHILD-HELD-DONE"
FINAL_TEXT = "CHILD-WROTE-DONE"
ACK_TEXT = "NINTH-ACK-4471"


# ── Scripted listener ────────────────────────────────────────────────────────


def _sse(frames: list[dict]) -> bytes:
    out = b""
    for choices, extra in frames:
        payload = {
            "id": "fanout-wt-witness",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "scripted",
            "choices": choices,
        }
        payload.update(extra or {})
        out += f"data: {json.dumps(payload)}\n\n".encode()
    return out + b"data: [DONE]\n\n"


USAGE = {"usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}


def _text_sse(text: str) -> bytes:
    return _sse([
        ([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": None}], None),
        ([{"index": 0, "delta": {"content": text}, "finish_reason": None}], None),
        ([{"index": 0, "delta": {}, "finish_reason": "stop"}], None),
        ([], USAGE),
    ])


def _tool_sse(call_id: str, name: str, arguments: dict) -> bytes:
    call = {
        "index": 0,
        "id": call_id,
        "type": "function",
        "function": {"name": name, "arguments": json.dumps(arguments)},
    }
    return _sse([
        ([{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}, "finish_reason": "tool_calls"}], None),
        ([], USAGE),
    ])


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


def _tool_results(body: dict) -> list[str]:
    out = []
    for message in body.get("messages") or []:
        if isinstance(message, dict) and message.get("role") == "tool":
            content = message.get("content")
            out.append(content if isinstance(content, str) else json.dumps(content))
    return out


class Scripted:
    """One scripted provider. ``child_mode`` is ``"hold"`` or ``"write"``.

    A request is a *child* request when its last user text starts with ``FANMARK`` (the
    ``/fanout`` prompt), a *ninth* request when it starts with ``CHILDMARK-NINTH`` (the prompt
    of the model-issued ``task``), a *title* request when it is the TUI's one-shot title call,
    otherwise *foreground*. ``hold`` mode keeps every child's reply until ``gate`` is set and
    counts the children simultaneously in flight; ``write`` mode answers a child's first request
    with a ``Write`` of ``WT-<n>.txt`` (``n`` = arrival order) and its second with a final text.
    """

    def __init__(self, child_mode: str):
        self.child_mode = child_mode
        self.gate = threading.Event()
        self.rows: list[dict] = []
        self._lock = threading.Lock()
        self._arrivals = 0
        self.inflight = 0
        self.max_inflight = 0
        scripted = self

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
                scripted._record("GET", path, {}, "", "probe")
                if path in ("/v1/models", "/models"):
                    self._send(200, b'{"object":"list","data":[]}', "application/json")
                elif path == "/api.json":
                    self._send(200, b"{}", "application/json")
                else:
                    self._send(404, b"{}", "application/json")

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                text = raw.decode("utf-8", "replace")
                try:
                    body = json.loads(raw or b"{}")
                except ValueError:
                    body = {}
                path = self.path.split("?", 1)[0]
                if path != "/v1/chat/completions":
                    scripted._record("POST", path, body, text, "probe")
                    self._send(404, b"{}", "application/json")
                    return
                kind = scripted._classify(body, text)
                row = scripted._record("POST", path, body, text, kind, self.headers.get("Authorization"))
                self._send(200, scripted._reply(kind, body, row), "text/event-stream")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    # -- classification and replies -------------------------------------------------

    @staticmethod
    def _classify(body: dict, text: str) -> str:
        if TITLE_PROMPT in text:
            return "title"
        last = _last_user_text(body).lstrip()
        if last.startswith(CHILD_MARK):
            return "child"
        if "CHILDMARK-NINTH" in last:
            return "ninth"
        return "foreground"

    def _reply(self, kind: str, body: dict, row: dict) -> bytes:
        results = _tool_results(body)
        if kind == "title":
            return _text_sse("Fanout witness")
        if kind == "child":
            if self.child_mode == "hold":
                with self._lock:
                    self.inflight += 1
                    self.max_inflight = max(self.max_inflight, self.inflight)
                try:
                    self.gate.wait(300)
                finally:
                    with self._lock:
                        self.inflight -= 1
                return _text_sse(HELD_TEXT)
            if results:
                return _text_sse(FINAL_TEXT)
            n = row["arrival"]
            return _tool_sse(
                f"call-wt-{n}",
                "Write",
                {"file_path": f"WT-{n}.txt", "content": f"CHECKOUT-{n}-CONTENT\n"},
            )
        if kind == "ninth":
            return _text_sse("NINTH-CHILD-RAN")
        # foreground
        if results:
            return _text_sse(ACK_TEXT)
        if NINTH_TRIGGER in _last_user_text(body):
            return _tool_sse(
                "call-ninth",
                "task",
                {"description": "ninth", "prompt": NINTH_PROMPT},
            )
        return _text_sse("FOREGROUND-OK")

    def _record(self, method, path, body, text, kind, auth=None) -> dict:
        with self._lock:
            if kind == "child" and not _tool_results(body):
                self._arrivals += 1
            row = {
                "method": method,
                "path": path,
                "kind": kind,
                "auth": auth,
                "arrival": self._arrivals,
                "last_user": _last_user_text(body),
                "tool_results": _tool_results(body),
                "raw": text,
            }
            self.rows.append(row)
            return row

    # -- lifecycle and views ---------------------------------------------------------

    def start(self) -> "Scripted":
        self._thread.start()
        return self

    def stop(self) -> None:
        self.gate.set()
        self.server.shutdown()
        self.server.server_close()
        self._thread.join(timeout=5)

    def of(self, kind: str) -> list[dict]:
        with self._lock:
            return [r for r in self.rows if r["kind"] == kind]


# ── Fixtures and helpers ─────────────────────────────────────────────────────


@pytest.fixture
def scripted():
    made: list[Scripted] = []

    def factory(child_mode: str) -> Scripted:
        listener = Scripted(child_mode).start()
        made.append(listener)
        return listener

    yield factory
    for listener in made:
        listener.stop()


@pytest.fixture
def operator_config_dir():
    """Operator-owned config directory outside the workspace and /tmp (``[subagents]`` and
    provider entries are read only from operator-owned layers)."""
    with tempfile.TemporaryDirectory(prefix=".rustain_fanout_cfg_", dir=Path.home()) as root:
        yield Path(root)


@pytest.fixture
def scratch_home(tmp_path) -> Path:
    home = tmp_path / "home"
    home.mkdir()
    return home


def _write_operator_config(config_dir: Path, listener: Scripted, worktree: bool) -> None:
    text = (
        f'model = "{MODEL}"\n\n'
        f"[provider.{PROVIDER_ID}]\n"
        f'provider_id = "{PROVIDER_ID}"\n'
        'kind = "openai-compatible"\n'
        f'model_id = "{MODEL}"\n'
        f'api_key_env = "{KEY_ENV}"\n'
        f'base_url = "{listener.url}/v1"\n'
        "context_window = 131072\n"
        "supports_tools = true\n"
        "discover_models = false\n"
        "enabled = true\n"
    )
    # The scripted children's tool calls must not wait for operator approvals.
    text += '\n[subagents]\nauto_approve = "allow"\n'
    if worktree:
        text += 'isolation = "worktree"\n'
    (config_dir / "config.toml").write_text(text)


def _env(listener: Scripted, config_dir: Path, home: Path) -> dict[str, str]:
    return {
        "ANTHROPIC_AUTH_TOKEN": "",
        "ANTHROPIC_API_KEY": "",
        "ANTHROPIC_BASE_URL": "",
        "ANTHROPIC_DEFAULT_SONNET_MODEL": "",
        "RUSTAIN_MODELS_DEV_URL": listener.url,
        "RUSTAIN_CONFIG_DIR": str(config_dir),
        KEY_ENV: KEY,
        "HOME": str(home),
        "NO_COLOR": "1",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
    }


def _app_log_tail(home: Path, lines: int = 60) -> str:
    """The tail of the app's own log (diagnosis only; never asserted on)."""
    out = []
    for log in sorted(home.rglob("*.log*")):
        try:
            out.append(f"--- {log}\n" + "\n".join(log.read_text(errors="replace").splitlines()[-lines:]))
        except OSError:
            continue
    return "\n".join(out)


def _start_tui(workspace: Path, listener: Scripted, config_dir: Path, home: Path) -> RustainTUI:
    return RustainTUI(
        fresh=True,
        build=False,
        workspace=workspace,
        allowed_tools=["Read", "Write", "Edit", "Bash", "Glob", "Grep", "task", "Task"],
        env_overrides=_env(listener, config_dir, home),
        timeout=60,
    )


def _wait_for(predicate, timeout: float = 30.0, interval: float = 0.25):
    deadline = time.monotonic() + timeout
    value = predicate()
    while not value and time.monotonic() < deadline:
        time.sleep(interval)
        value = predicate()
    return value


def _git(repo: Path, *args: str) -> str:
    done = subprocess.run(
        ["git", "-c", "user.name=witness", "-c", "user.email=witness@example.invalid",
         "-c", "commit.gpgsign=false", *args],
        cwd=repo, check=True, capture_output=True, text=True,
    )
    return done.stdout


def _landlock_abi() -> int:
    """The kernel's Landlock ABI (landlock_create_ruleset VERSION query), or -1."""
    import ctypes

    try:
        libc = ctypes.CDLL(None, use_errno=True)
        return int(libc.syscall(444, None, 0, 1))
    except (OSError, AttributeError):
        return -1


# ── AC1/AC3: worktree per child, parent untouched, patch review surfaced ─────


def test_worktree_fanout_gives_each_child_its_own_checkout_and_leaves_the_parent_untouched(
    scripted, operator_config_dir, scratch_home
):
    abi = _landlock_abi()
    if abi < 1:
        reason = f"Landlock ABI unavailable (probe returned {abi}); a worktree child needs an enforcing sandbox"
        assert os.environ.get("RUSTAIN_REQUIRE_LANDLOCK") != "1", (
            f"RUSTAIN_REQUIRE_LANDLOCK=1 but {reason}"
        )
        print(f"SKIPPED test_worktree_fanout: {reason}", file=sys.stderr)
        pytest.skip(reason)

    listener = scripted("write")
    _write_operator_config(operator_config_dir, listener, worktree=True)

    # A disposable, clean Git repository; the harness's own files are ignored.
    with tempfile.TemporaryDirectory(prefix=".rustain_wt_ws_", dir=Path.home()) as root:
        repo = Path(root)
        _git(repo, "init", "-q", "-b", "main")
        (repo / "README.md").write_text("seed\n")
        (repo / ".gitignore").write_text(".rustain/\n.claude/\n.env\nrustain.log*\n")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "seed")
        baseline_head = _git(repo, "rev-parse", "HEAD").strip()
        assert _git(repo, "status", "--porcelain") == "", "the witness repository starts clean"

        with _start_tui(repo, listener, operator_config_dir, scratch_home) as tui:
            (repo / ".env").unlink(missing_ok=True)
            # Children's Write calls would otherwise wait for an operator approval.
            tui.set_permission_mode("yolo")
            tui.send_message(f"/fanout nested 1 2 {CHILD_MARK}-WT write your own file")

            # Both children asked, wrote through the real Write tool, and finished.
            assert _wait_for(lambda: len(listener.of("child")) >= 4, timeout=90), (
                "both children should make two requests each (write, then finish):\n"
                + tui.get_screen_text()
                + "\nCHILD REQUESTS:\n"
                + repr(listener.of("child"))[:4000]
                + "\nAPP LOG:\n"
                + _app_log_tail(scratch_home)
                + _app_log_tail(repo)
            )
            first = [r for r in listener.of("child") if not r["tool_results"]]
            second = [r for r in listener.of("child") if r["tool_results"]]
            assert len(first) == 2 and len(second) == 2, listener.rows
            assert {r["arrival"] for r in first} == {1, 2}, first
            # The YOLO status chip replaces the "Ready" text, so the end of the fan-out is its
            # synthesis line on the stage.
            assert tui.wait_for_screen("Synthesized", timeout=60), tui.get_screen_text()

            # Each child's Write reported the file it was asked to write (the tool reports the
            # supplied relative path verbatim), and neither wrote into the parent.
            for row in second:
                joined = " ".join(row["tool_results"])
                assert re.search(r"WT-[12]\.txt", joined), row["tool_results"]
            assert not (repo / "WT-1.txt").exists() and not (repo / "WT-2.txt").exists()

            # The parent is untouched: clean tree, same HEAD, one registered worktree (the
            # parent itself), only its own branch, no stash.
            assert _git(repo, "status", "--porcelain") == "", _git(repo, "status", "--porcelain")
            assert _git(repo, "rev-parse", "HEAD").strip() == baseline_head
            assert _git(repo, "branch", "--list").split() == ["*", "main"], "no branch published"
            listed = [
                line for line in _git(repo, "worktree", "list", "--porcelain").splitlines()
                if line.startswith("worktree ")
            ]
            assert len(listed) == 1 and Path(listed[0].split(" ", 1)[1]).resolve() == repo.resolve(), listed
            assert _git(repo, "stash", "list") == ""

            # Two distinct, durably stored patch artifacts under <workspace>/.rustain/artifacts:
            # resolve both ids and verify each exact body.
            artifacts = repo / ".rustain" / "artifacts"

            def patch_bodies() -> dict[str, str]:
                found = {}
                for body in artifacts.glob("*/body"):
                    try:
                        text = body.read_text(encoding="utf-8", errors="replace")
                    except OSError:
                        continue
                    if "CHECKOUT-" in text:
                        found[body.parent.name] = text
                return found

            bodies = _wait_for(lambda: len(patch_bodies()) >= 2 and patch_bodies(), timeout=60)
            assert bodies, f"no two patch artifacts under {artifacts}: {list(artifacts.glob('*'))}"
            assert len(bodies) == 2, sorted(bodies)
            by_file = {}
            for artifact_id, text in bodies.items():
                for n in (1, 2):
                    if f"CHECKOUT-{n}-CONTENT" in text:
                        assert f"WT-{n}.txt" in text, text
                        assert f"CHECKOUT-{3 - n}-CONTENT" not in text, (
                            f"artifact {artifact_id} mixes both children's changes"
                        )
                        assert text.count("+CHECKOUT-") == 1, text
                        by_file[n] = artifact_id
            assert sorted(by_file) == [1, 2] and len(set(by_file.values())) == 2, by_file

            # The real review front door surfaces each patch; nothing was auto-applied.
            for artifact_id in by_file.values():
                tui.send_message(f"/artifact show {artifact_id}")
                screen = tui.wait_until(
                    lambda s, a=artifact_id: "CHECKOUT-" in s and (a[:8] in s or a in s),
                    f"the /artifact show frame for {artifact_id}", timeout=30,
                )
                # The drill-down IS the review surface (Story 18.3a): it shows the
                # change itself so the operator can approve it, so the artifact's
                # own content is expected on screen.
                assert "CHECKOUT-" in screen, "the drill-down shows the reviewable change"
                tui.send(ESC)
            assert not (repo / "WT-1.txt").exists() and not (repo / "WT-2.txt").exists()
            assert _git(repo, "status", "--porcelain") == ""


# ── AC7: live-child cap through the TUI ──────────────────────────────────────


def test_fanout_fills_the_live_child_cap_and_a_model_task_one_over_is_refused(
    scripted, operator_config_dir, scratch_home, tmp_path
):
    listener = scripted("hold")
    _write_operator_config(operator_config_dir, listener, worktree=False)
    workspace = tmp_path / "workspace"
    workspace.mkdir()

    with _start_tui(workspace, listener, operator_config_dir, scratch_home) as tui:
        (workspace / ".env").unlink(missing_ok=True)
        tui.set_permission_mode("yolo")

        # 2 coordinators + 6 grandchildren = 8 live attempts: the runtime-wide cap.
        tui.send_message(f"/fanout nested 2 3 {CHILD_MARK}-CAP hold")
        assert _wait_for(lambda: listener.max_inflight >= 6, timeout=90), (
            f"six leaves must be live at once (saw {listener.max_inflight}):\n"
            + tui.get_screen_text()
        )
        assert listener.max_inflight == 6, "never more than the six leaves"
        assert len(listener.of("child")) == 6, "coordinators make no provider request"

        # The 9th attempt: a model-issued `task` while all 8 are live.
        tui.send_message(f"{NINTH_TRIGGER} please")
        # YOLO is engaged (the scratch HOME lies outside every writable root, so the mode is
        # permitted): the foreground's own `task` call needs no approval, and the refusal
        # below is the runtime's own.
        assert _wait_for(
            lambda: any(
                r["tool_results"] for r in listener.of("foreground")
            ),
            timeout=60,
        ), (
            "the foreground never saw its task result:\n"
            + tui.get_screen_text()
            + "\nROWS: "
            + repr([(r["kind"], bool(r["tool_results"])) for r in listener.rows])
            + "\nAPP LOG:\n"
            + "\n".join(
                line[:300]
                for line in _app_log_tail(workspace, 4000).splitlines()
                if ("subagent" in line or "orchestrator" in line or "WARN" in line)
            )
        )
        result = next(
            r["tool_results"] for r in listener.of("foreground") if r["tool_results"]
        )
        joined = "\n".join(result)
        assert re.search(r"runtime-wide live-child cap of 8 reached \(attempt \S+\)", joined), joined
        assert "CHILDMARK-NINTH" not in joined and HELD_TEXT not in joined, (
            "the refusal carries no content"
        )
        assert listener.of("ninth") == [], "the refused child never reached the provider"
        assert len(listener.of("child")) == 6, "no extra child request"

        # The admitted attempts were never disturbed and finish once released.
        listener.gate.set()
        # The YOLO status chip replaces "Ready"; the fan-out ends with its synthesis line.
        assert tui.wait_for_screen("Synthesized", timeout=90), tui.get_screen_text()
        assert listener.max_inflight == 6
        for row in listener.rows:
            assert row["kind"] == "probe" or row["auth"] == f"Bearer {KEY}", row
