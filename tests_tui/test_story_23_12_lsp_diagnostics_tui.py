"""Story 23.12 front-door witnesses: the `Diagnostics` tool through the writable local TUI (PTY).

The foreground TUI is the only host that offers `Diagnostics` (``ask``, ACP and the daemon never do).
The pinned binary (``RUSTAIN_TUI_BINARY``, built with ``--features lsp-diagnostics``) runs with an
operator-owned configuration directory that holds one scripted loopback provider entry and the
trusted ``lsp-servers.toml`` registration naming a scripted stand-in language server (a bash script,
not a real server). The provider issues Write/Edit/Bash and ``Diagnostics`` tool calls; what is
asserted is what the binary put on the wire to the provider (the tool results the model saw, the
advertised tool list) and whether the registered server was ever started.

Launch evidence: a confined server cannot write, so "no server was started" is the access time of a
registered read-only probe file that the server reads first (calibrated on this filesystem; a NOTE is
printed when access times are not observable).

Skips are loud (``SKIPPED:``): kernel older than 6.12 (no Landlock ABI 6; ``RUSTAIN_REQUIRE_LANDLOCK=1``
turns the skip into a failure), no ``RUSTAIN_TUI_BINARY``, or a binary built without the
``lsp-diagnostics`` feature (the registration file name is compiled out). A binary that has the feature
but does not offer ``Diagnostics`` FAILS. The inherited-descriptor witness cannot be driven from this
harness (it spawns with no extra descriptors) and stays at the native confinement tests in
``src/adapters/lsp_diagnostics/tests.rs``.

Run:
    RUSTAIN_TUI_BINARY=target/debug/rustain pytest tests_tui/test_story_23_12_lsp_diagnostics_tui.py

Registered in ``tests_tui/lanes.json`` (``core``); the skips are named in ``skip-allowlist.json``.
"""

from __future__ import annotations

import json
import os
import platform
import re
import shutil
import subprocess
import stat
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

from harness import RustainTUI, workspace_config_text

MODEL = "lsp-witness-model"
KEY_ENV, KEY = "LSP_WITNESS_KEY", "canary-cred-lsp-3d9a"
FINAL = "LSP-WITNESS-DONE-7c1d"
TITLE_PROMPT = "Generate a concise title"
BAD_SRC = 'fn main() { let x: u32 = "BAD"; }\n'
EXTERNAL_SRC = 'fn main() { let x: u32 = "BAD"; } // changed behind the agent'
CLEAN_MARK = "completed the check and reported no diagnostics"
FOUND_MARK = "reported by the language server"
ENV_CANARY_NAME, ENV_CANARY_VALUE = "RUSTAIN_WITNESS_ENV_CANARY", "env-canary-5f3a9c1e77"
SECRETS = (
    "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
    "AKIAABCDEFGHIJKLMNOP",
    "sk-abcdefghijklmnopqrstuvwxyz0123",
)
FEATURE_PROBE = b"lsp-servers.toml"
LONG_AGO = 946684800  # 2000-01-01

SERVER = r"""
for a in "$@"; do case $a in *=*) declare "${a%%=*}=${a#*=}" ;; esac; done
[ -n "${PROBE-}" ] && IFS= read -r _probe < "$PROBE"
frame() {
  local len=0 line
  while IFS= read -r line; do
    line=${line%$'\r'}
    [ -z "$line" ] && break
    case $line in Content-Length:*) len=${line#*:}; len=${len// /} ;; esac
  done
  BODY=$(head -c "$len")
}
send() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
case ${MODE-normal} in
  crash) exit 3 ;;
esac
frame
case ${MODE-normal} in
  nopull) send '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'; exit 0 ;;
  garbage) printf 'this is not a frame\r\n\r\n'; exit 0 ;;
  huge) printf 'Content-Length: 2097152\r\n\r\n'; exit 0 ;;
esac
send '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"diagnosticProvider":{"interFileDependencies":false,"workspaceDiagnostics":false}}}}'
frame
frame
DOC=$BODY
case ${MODE-normal} in
  hang) sleep 300 ;;
esac
frame
if [ "${MODE-normal}" = env ]; then
  case $(declare -x; compgen -e) in *"$NEEDLE"*) E=leaked ;; *) E=clean ;; esac
  send '{"jsonrpc":"2.0","id":2,"result":{"kind":"full","items":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"message":"ENV='"$E"'"}]}}'
  exit 0
fi
if [ "${MODE-normal}" = secret ]; then
  send '{"jsonrpc":"2.0","id":2,"result":{"kind":"full","items":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"severity":1,"code":"ghp_abcdefghijklmnopqrstuvwxyz0123456789","source":"lint-AKIAABCDEFGHIJKLMNOP","message":"the literal sk-abcdefghijklmnopqrstuvwxyz0123 is exposed"}]}}'
  exit 0
fi
OTHER='"relatedDocuments":{"file:///ws/neighbour.rs":{"kind":"full","items":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"message":"NEIGHBOUR-CANARY"}]}}'
case $DOC in
  *BAD*) send '{"jsonrpc":"2.0","id":2,"result":{"kind":"full",'"$OTHER"',"items":[{"range":{"start":{"line":0,"character":4},"end":{"line":0,"character":7}},"severity":1,"code":"E1","source":"fake","message":"mismatched types: expected u32"}]}}' ;;
  *) send '{"jsonrpc":"2.0","id":2,"result":{"kind":"full","items":[]}}' ;;
esac
"""


# ── Skip gates (loud) ────────────────────────────────────────────────────────


def _skip(reason: str) -> None:
    if os.environ.get("RUSTAIN_REQUIRE_LANDLOCK") == "1" and "kernel" in reason:
        pytest.fail(f"RUSTAIN_REQUIRE_LANDLOCK=1 but {reason}")
    pytest.skip(f"SKIPPED: {reason}")


def _kernel_has_scope_abi() -> bool:
    match = re.match(r"(\d+)\.(\d+)", platform.release())
    return bool(match) and (int(match[1]), int(match[2])) >= (6, 12)


def _binary_has_feature(binary: Path) -> bool:
    keep = b""
    with binary.open("rb") as handle:
        while chunk := handle.read(1 << 22):
            if FEATURE_PROBE in keep + chunk:
                return True
            keep = chunk[-len(FEATURE_PROBE):]
    return False


@pytest.fixture(autouse=True)
def _gates():
    if not _kernel_has_scope_abi():
        _skip(f"kernel {platform.release()} is older than 6.12: no Landlock ABI 6 for a confined language server")
    override = os.environ.get("RUSTAIN_TUI_BINARY", "").strip()
    if not override:
        _skip("RUSTAIN_TUI_BINARY is not set: build with --features lsp-diagnostics and point it at the binary")
    binary = Path(override).resolve()
    if not binary.is_file():
        _skip(f"RUSTAIN_TUI_BINARY={binary} does not exist")
    if not _binary_has_feature(binary):
        _skip("the binary was built without the `lsp-diagnostics` feature")


# ── Scripted loopback provider (OpenAI-compatible, 127.0.0.1 only) ───────────


def _frame(choices, extra=None) -> bytes:
    payload = {"id": "lsp-witness", "object": "chat.completion.chunk", "created": 0,
               "model": "scripted", "choices": choices}
    payload.update(extra or {})
    return f"data: {json.dumps(payload)}\n\n".encode()


_USAGE = {"usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}


def _text_sse(text: str) -> bytes:
    return (
        _frame([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": None}])
        + _frame([{"index": 0, "delta": {"content": text}, "finish_reason": None}])
        + _frame([{"index": 0, "delta": {}, "finish_reason": "stop"}])
        + _frame([], _USAGE) + b"data: [DONE]\n\n"
    )


def _tool_sse(index: int, name: str, args: dict) -> bytes:
    call = {"index": 0, "id": f"call-{index}", "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)}}
    return (
        _frame([{"index": 0, "delta": {"role": "assistant", "content": None, "tool_calls": [call]},
                 "finish_reason": None}])
        + _frame([{"index": 0, "delta": {}, "finish_reason": "tool_calls"}])
        + _frame([], _USAGE) + b"data: [DONE]\n\n"
    )


def write(path, content):
    return ("Write", {"file_path": path, "content": content})


def edit(path, old, new):
    return ("Edit", {"file_path": path, "old_string": old, "new_string": new})


def bash(command):
    return ("Bash", {"command": command, "description": "witness"})


def diagnostics(path):
    return ("Diagnostics", {"file_path": path})


class Provider:
    """One scripted tool call per turn request, then ``FINAL``; every request body is kept."""

    def __init__(self, steps):
        self.steps = steps
        self.rows = []
        self._lock = threading.Lock()
        provider = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _send(self, status, body, content_type):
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
                if self.path.split("?", 1)[0] != "/v1/chat/completions":
                    self._send(404, b"{}", "application/json")
                elif TITLE_PROMPT in text:
                    self._send(200, _text_sse("LSP witness"), "text/event-stream")
                else:
                    index = provider._record(body, text)
                    if index < len(provider.steps):
                        name, args = provider.steps[index]
                        self._send(200, _tool_sse(index, name, args), "text/event-stream")
                    else:
                        self._send(200, _text_sse(FINAL), "text/event-stream")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self._thread.start()

    def _record(self, body, text) -> int:
        with self._lock:
            self.rows.append({
                "tools": [t.get("function", {}).get("name") for t in body.get("tools") or []],
                "tool_results": [m.get("content") if isinstance(m.get("content"), str) else json.dumps(m.get("content"))
                                 for m in body.get("messages") or [] if m.get("role") == "tool"],
                "raw": text,
            })
            return len(self.rows) - 1

    def turns(self):
        with self._lock:
            return list(self.rows)

    def stop(self):
        self.server.shutdown()
        self.server.server_close()
        self._thread.join(timeout=5)


# ── Trusted registration fixture ─────────────────────────────────────────────


class Probe:
    def __init__(self, path: Path):
        self.path = path
        path.write_text("probe\n")
        path.chmod(0o600)
        self._arm()
        path.read_bytes()
        self.observable = self.touched()
        self._arm()

    def _arm(self):
        os.utime(self.path, (LONG_AGO, LONG_AGO))

    def touched(self) -> bool:
        return self.path.stat().st_atime > LONG_AGO + 86400

    def assert_not_launched(self, what):
        if self.observable:
            assert not self.touched(), f"{what}: the language server was started"
        else:
            print(f"NOTE {what}: access times are not observable here; launch not asserted")

    def assert_launched(self, what):
        if self.observable:
            assert self.touched(), f"{what}: the server was never started"


def _system_read_paths() -> list[str]:
    found = sorted({os.path.realpath(p) for p in ("/usr", "/lib", "/lib64", "/bin", "/etc/ld.so.cache")
                    if os.path.exists(p)})
    return [p for p in found if not any(o != p and p.startswith(o.rstrip("/") + "/") for o in found)]


def _toml_list(items) -> str:
    return ", ".join(json.dumps(i) for i in items)


class World:
    """Operator config dir + program dir + probe (under HOME: the target tmp chain is group-writable)."""

    def __init__(self, provider: Provider, mode="normal", extra=None, real=None, tui_env=None, sysroot=None):
        self._root = tempfile.TemporaryDirectory(prefix=".rustain_lsp_", dir=Path.home())
        root = Path(os.path.realpath(self._root.name))
        self.cfg, self.bin = root / "cfg", root / "bin"
        self.cfg.mkdir()
        self.bin.mkdir()
        self.probe = None
        if real is None:
            bash_path = next(os.path.realpath(p) for p in ("/usr/bin/bash", "/bin/bash") if os.path.exists(p))
            script = self.bin / "server.sh"
            script.write_text(f"#!{bash_path}\n{SERVER}")
            script.chmod(0o700)
            self.probe = Probe(root / "probe")
            args = [f"MODE={mode}", f"PROBE={self.probe.path}"] + [f"{k}={v}" for k, v in (extra or {}).items()]
            command, reads = str(script), _system_read_paths() + [str(self.probe.path)]
        else:
            command, reads, args = real[0], _system_read_paths() + [real[1]], []
        registry = self.cfg / "lsp-servers.toml"
        registry.write_text(
            "[[server]]\nlanguage_id = \"rust\"\nextensions = [\"rs\"]\n"
            f"command = {json.dumps(command)}\nargs = [{_toml_list(args)}]\n"
            f"read_paths = [{_toml_list(reads)}]\n"
            + (f'initialization = "rust-project"\nsysroot = {json.dumps(sysroot)}\n' if sysroot else ""))
        registry.chmod(0o600)
        allow = ["Read", "Write", "Edit", "Bash", "Glob", "Grep", "Diagnostics"]
        (self.cfg / "config.toml").write_text(
            f'model = "{MODEL}"\n\n[provider.witness]\nprovider_id = "witness"\nkind = "openai-compatible"\n'
            f'model_id = "{MODEL}"\napi_key_env = "{KEY_ENV}"\nbase_url = "{provider.url}/v1"\n'
            "context_window = 131072\nsupports_tools = true\ndiscover_models = false\nenabled = true\n\n"
            + workspace_config_text(allow))
        self.env = {
            "ANTHROPIC_AUTH_TOKEN": "", "ANTHROPIC_API_KEY": "", "ANTHROPIC_BASE_URL": "",
            "ANTHROPIC_DEFAULT_SONNET_MODEL": "",
            "RUSTAIN_MODELS_DEV_URL": provider.url,
            "RUSTAIN_CONFIG_DIR": str(self.cfg),
            KEY_ENV: KEY,
            "NO_COLOR": "1", "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
            **(tui_env or {}),
        }

    def close(self):
        self._root.cleanup()


@pytest.fixture
def run_exchange(tmp_path):
    """``run(steps, **world)`` -> (provider, tui screen, workspace, world); everything is torn down after."""
    cleanups = []

    def run(steps, timeout=150, tui_args=None, data=None, **world_args):
        provider = Provider(steps)
        world = World(provider, **world_args)
        cleanups.extend([provider.stop, world.close])
        home = tmp_path / "home"
        home.mkdir(exist_ok=True)
        workspace = tmp_path / "workspace"
        workspace.mkdir(exist_ok=True)
        world.env["HOME"] = str(home)
        if data is not None:
            world.env["RUSTAIN_DATA_DIR"] = str(data)
        with RustainTUI(fresh=True, build=False, workspace=workspace, allowed_tools=[],
                        env_overrides=world.env, timeout=60, extra_args=tui_args) as tui:
            tui.send_message("diagnostics witness")
            deadline = time.monotonic() + timeout
            screen = ""
            while time.monotonic() < deadline:
                screen = tui.get_screen_text()
                if "[y] Allow" in screen:
                    tui.approve_permission()
                    continue
                if len(provider.turns()) > len(steps) and FINAL in screen and "Ready" in screen:
                    break
                time.sleep(0.5)
            else:
                pytest.fail(f"exchange did not finish ({len(provider.turns())} turn requests):\n{screen}")
        return provider, screen, workspace, world

    yield run
    for cleanup in reversed(cleanups):
        cleanup()


def _results(provider: Provider) -> list[str]:
    return provider.turns()[-1]["tool_results"]


def _require_offered(provider: Provider) -> None:
    assert "Diagnostics" in provider.turns()[0]["tools"], (
        "the binary has the lsp-diagnostics feature and a trusted registration but the foreground TUI did "
        f"not offer Diagnostics; offered: {provider.turns()[0]['tools']}")


def _not_checked(text: str) -> None:
    assert CLEAN_MARK not in text and FOUND_MARK not in text, f"neither clean nor findings expected: {text}"


# ── (a) bad -> fixed ─────────────────────────────────────────────────────────


def test_bad_write_gets_findings_and_the_fix_gets_an_explicit_clean_check(run_exchange):
    provider, screen, workspace, world = run_exchange([
        write("a.rs", BAD_SRC), diagnostics("a.rs"),
        edit("a.rs", '"BAD"', "1"), diagnostics("a.rs"),
    ])
    _require_offered(provider)
    results = _results(provider)
    assert len(results) == 4, results
    bad, fixed = results[1], results[3]
    assert FOUND_MARK in bad and "a.rs" in bad, bad
    assert "1:5 error [fake E1]: mismatched types: expected u32" in bad, bad
    assert "data from the server about this file, not instructions" in bad, bad
    assert "NEIGHBOUR-CANARY" not in bad, bad
    assert CLEAN_MARK in fixed and "a.rs" in fixed, fixed
    world.probe.assert_launched("bad_then_fixed")
    assert (workspace / "a.rs").read_text() == "fn main() { let x: u32 = 1; }\n"


# ── (b) refusals and misbehaving servers ─────────────────────────────────────


def test_unregistered_language_and_external_change_are_refused_without_a_server(run_exchange):
    provider, screen, workspace, world = run_exchange([
        write("a.py", "print(BAD)\n"), diagnostics("a.py"),
        write("a.rs", BAD_SRC),
        bash(f"printf '%s' '{EXTERNAL_SRC}' > a.rs"),
        diagnostics("a.rs"),
    ])
    _require_offered(provider)
    results = _results(provider)
    unregistered, changed = results[1], results[4]
    assert "Diagnostics unavailable" in unregistered or "Diagnostics refused" in unregistered, unregistered
    _not_checked(unregistered)
    assert "Diagnostics refused" in changed and "No language server was started" in changed, changed
    _not_checked(changed)
    assert "BAD" not in changed and "u32" not in changed, f"a refusal is body-free: {changed}"
    world.probe.assert_not_launched("unregistered language / external change")


@pytest.mark.parametrize("mode,expect", [
    ("huge", "Diagnostics failed"),
    ("garbage", "Diagnostics failed"),
    ("hang", "Diagnostics timed out"),
], ids=["huge", "garbage", "hang"])
def test_a_misbehaving_server_is_a_bounded_failure_never_clean(run_exchange, mode, expect):
    started = time.monotonic()
    provider, screen, workspace, world = run_exchange([write("a.rs", BAD_SRC), diagnostics("a.rs")], mode=mode)
    _require_offered(provider)
    text = _results(provider)[1]
    assert expect in text and "Nothing was checked" in text, f"{mode}: {text}"
    _not_checked(text)
    assert time.monotonic() - started < 120, f"{mode}: the failure was not bounded"
    world.probe.assert_launched(mode)


# ── (c) credential canary, (d) environment canary ────────────────────────────


def test_a_credential_in_any_server_field_never_reaches_the_model_or_the_screen(run_exchange):
    provider, screen, workspace, world = run_exchange([write("a.rs", BAD_SRC), diagnostics("a.rs")], mode="secret")
    _require_offered(provider)
    text = _results(provider)[1]
    assert FOUND_MARK in text, f"the finding itself must still be reported: {text}"
    everything = "\n".join(row["raw"] for row in provider.turns()) + screen
    log = workspace / "rustain.log"
    if log.exists():
        everything += log.read_text(errors="replace")
    for canary in SECRETS:
        assert canary not in everything, f"credential canary {canary} escaped"


def test_a_credential_canary_is_absent_from_the_trace_its_export_and_a_resumed_session(
        run_exchange):
    """The tool result is neither recorded in the local trace nor leaked into the artifacts a
    resumed session or an export carries: scan every file the run left behind."""
    data = Path(tempfile.mkdtemp(prefix=".rustain_lsp_data_", dir=Path.home()))
    out = Path(tempfile.mkdtemp(prefix=".rustain_lsp_out_", dir=Path.home()))
    try:
        provider, screen, workspace, world = run_exchange(
            [write("a.rs", BAD_SRC), diagnostics("a.rs")], mode="secret", tui_args=["--record-local-traces"],
            data=data)
        _require_offered(provider)
        assert FOUND_MARK in _results(provider)[1]
        traces = sorted((data / "traces").glob("*.jsonl"))
        assert traces, f"--record-local-traces recorded nothing under {data}"
        session_id = traces[0].stem
        binary = os.environ["RUSTAIN_TUI_BINARY"]
        exported = out / "export.jsonl"
        env = {"PATH": os.environ["PATH"], "HOME": world.env["HOME"], "RUSTAIN_DATA_DIR": str(data),
               "RUSTAIN_CONFIG_DIR": world.env["RUSTAIN_CONFIG_DIR"]}
        done = subprocess.run([binary, "export", "--session-id", session_id, "--file", str(exported)],
                              env=env, capture_output=True, text=True, timeout=60)
        assert done.returncode == 0, (done.stdout, done.stderr)
        # Resume the same session and let it replay.
        with RustainTUI(fresh=False, build=False, workspace=workspace, allowed_tools=[],
                        env_overrides=world.env, timeout=60) as tui:
            deadline = time.monotonic() + 60
            replayed = ""
            while time.monotonic() < deadline:
                replayed = tui.get_screen_text()
                if "diagnostics witness" in replayed:
                    break
                time.sleep(0.5)
            else:
                pytest.fail(f"the session did not replay:\n{replayed}")
        artifacts = {"trace": traces[0].read_text(errors="replace"),
                     "export": exported.read_text(errors="replace"), "replay": replayed + screen}
        for path in data.rglob("*"):
            if path.is_file() and "traces" not in path.parts:
                artifacts[str(path.relative_to(data))] = path.read_text(errors="replace")
        for name, text in artifacts.items():
            for canary in SECRETS:
                assert canary not in text, f"credential canary {canary} escaped into {name}"
        for name in ("trace", "export"):
            for content in (FOUND_MARK, "a.rs", "Diagnostics", BAD_SRC.strip()):
                assert content not in artifacts[name], f"tool content {content!r} reached the {name}"
    finally:
        shutil.rmtree(data, ignore_errors=True)
        shutil.rmtree(out, ignore_errors=True)


def test_an_environment_canary_never_reaches_the_server(run_exchange):
    provider, screen, workspace, world = run_exchange(
        [write("a.rs", BAD_SRC), diagnostics("a.rs")], mode="env",
        extra={"NEEDLE": ENV_CANARY_VALUE}, tui_env={ENV_CANARY_NAME: ENV_CANARY_VALUE})
    _require_offered(provider)
    text = _results(provider)[1]
    assert "ENV=clean" in text, f"the server saw the inherited environment: {text}"
    assert ENV_CANARY_VALUE not in text


# ── Optional real server: rust-analyzer ──────────────────────────────────────


def _real_rust_analyzer():
    toolchains = Path.home() / ".rustup" / "toolchains"
    if not toolchains.is_dir():
        return None
    for toolchain in sorted(toolchains.iterdir()):
        binary = Path(os.path.realpath(toolchain / "bin" / "rust-analyzer"))
        if binary.name == "rust-analyzer" and binary.is_file():  # not the rustup proxy
            return str(binary), os.path.realpath(toolchain)
    return None


def _rustc_sysroot() -> str | None:
    import subprocess
    try:
        out = subprocess.run(["rustc", "--print", "sysroot"], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return None
    return os.path.realpath(out.stdout.strip()) if out.returncode == 0 and out.stdout.strip() else None


def _real_setup():
    real, sysroot = _real_rust_analyzer(), _rustc_sysroot()
    if real is None:
        pytest.skip("SKIPPED: no rust-analyzer binary under ~/.rustup/toolchains")
    if sysroot is None:
        pytest.skip("SKIPPED: `rustc --print sysroot` is unavailable")
    return real, sysroot


def test_real_rust_analyzer_with_a_rust_project_setup_finds_type_and_syntax_errors(run_exchange):
    real, sysroot = _real_setup()
    mismatch = 'fn main() { let x: u32 = "s"; }\n'
    fixed_src = "fn main() { let x: u32 = 1; let _ = x; }\n"
    syntax = "fn main( {\n"
    provider, screen, workspace, world = run_exchange([
        write("a.rs", mismatch), diagnostics("a.rs"),
        write("a.rs", fixed_src), diagnostics("a.rs"),
        write("b.rs", syntax), diagnostics("b.rs"),
    ], real=real, sysroot=sysroot)
    _require_offered(provider)
    results = _results(provider)
    bad, fixed, broken = results[1], results[3], results[5]
    report = (f"REAL SERVER {real[0]} (sysroot {sysroot}) returned\n  type mismatch -> {bad!r}\n"
              f"  fixed snippet -> {fixed!r}\n  syntax error  -> {broken!r}")
    print(report)
    assert FOUND_MARK in bad and "E0308" in bad, f"a type mismatch must yield an E0308 finding; {report}"
    assert CLEAN_MARK in fixed, f"the fixed file must be explicitly clean; {report}"
    assert FOUND_MARK in broken, f"a syntax error must yield findings; {report}"


def test_real_rust_analyzer_without_the_setup_is_reported_not_asserted(run_exchange):
    real, _sysroot = _real_setup()
    provider, screen, workspace, world = run_exchange([
        write("a.rs", 'fn main() { let x: u32 = "s"; }\n'), diagnostics("a.rs"),
    ], real=real)
    _require_offered(provider)
    text = _results(provider)[1]
    # Docs say an unconfigured rust-analyzer can yield a false clean; nothing is asserted on that
    # verdict, only reported so the evidence shows what the product returned.
    print(f"REAL SERVER {real[0]} registered WITHOUT `initialization` returned: {text!r}"
          f" ({'plain clean' if CLEAN_MARK in text else 'not a plain clean'})")
