"""Pytest configuration and shared fixtures for rustain TUI E2E tests."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from contextlib import suppress
from pathlib import Path

import pytest

# Ensure tests_tui/ is on the import path
sys.path.insert(0, str(Path(__file__).parent))

# Lane guard: assigns every test to one lane (lanes.json) and fails collection otherwise.
pytest_plugins = ("lane_guard",)

import harness
from harness import RustainTUI, PROJECT_ROOT, BINARY, CTRL_X


# ── Fixtures ─────────────────────────────────────────────────────────────────

_TUI_ROOT = Path(__file__).resolve().parent
_NAMED_PTY_SPAWNS = {
    "test_story_19_21_act1_distribution.py::test_act1_daemon_crash_restart": 3,
    "test_story_19_21b_standalone_modes.py::test_standalone_auto_mode_still_requires_human_send[yolo]": 1,
    "test_story_19_21b_standalone_modes.py::test_standalone_auto_mode_still_requires_human_send[autoedit]": 1,
}


@pytest.fixture(autouse=True)
def _named_capture_geometry(request):
    """Set and measure the PTY geometry of the three captures without a size parameter."""
    path, _, case = request.node.nodeid.partition("::")
    # Pytest's root can be tests_tui/ or the product checkout. Keep the full
    # class/function/parameter suffix and normalize only the path.
    path = request.config.rootpath / path
    nodeid = f"{path.relative_to(_TUI_ROOT).as_posix()}::{case}" if path.is_relative_to(_TUI_ROOT) else ""
    expected_spawns = _NAMED_PTY_SPAWNS.get(nodeid)
    if expected_spawns is None:
        yield
        return

    dimensions = (24, 80)
    evidence = os.environ.get("RUSTAIN_NAMED_PTY_EVIDENCE")
    spawns = 0
    start = RustainTUI.start

    def start_with_observed_pty(tui):
        child = None
        spawn = harness.pexpect.spawn

        def observed_spawn(*args, **kwargs):
            nonlocal child, spawns
            child = spawn(*args, **kwargs)
            spawns += 1
            rows, columns = child.getwinsize()
            if evidence:
                Path(evidence).parent.mkdir(parents=True, exist_ok=True)
                with open(evidence, "a", encoding="utf-8") as stream:
                    stream.write(json.dumps({
                        "nodeid": nodeid, "spawn": spawns, "rows": rows, "columns": columns,
                    }) + "\n")
            assert (rows, columns) == dimensions, (
                f"{nodeid} spawn {spawns}: expected PTY size {dimensions}, got {(rows, columns)}"
            )
            return child

        try:
            with pytest.MonkeyPatch.context() as patch_spawn:
                patch_spawn.setattr(harness.pexpect, "spawn", observed_spawn)
                return start(tui)
        except BaseException:
            # A failed __enter__ does not run __exit__. A measurement failure
            # happens before start can take ownership of the spawned child.
            if child is not None and tui._child is not child:
                with suppress(Exception):
                    child.close(force=True)
            with suppress(Exception):
                tui.stop()
            raise

    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(harness, "TERM_ROWS", dimensions[0])
        patch.setattr(harness, "TERM_COLS", dimensions[1])
        patch.setattr(RustainTUI, "start", start_with_observed_pty)
        yield
    # A separate pytest teardown assertion leaves any original failure visible.
    assert spawns == expected_spawns, f"{nodeid}: expected {expected_spawns} PTY spawns, observed {spawns}"


@pytest.fixture(scope="session", autouse=True)
def build_binary():
    """Build once only when the caller has not supplied an immutable binary."""
    override = os.environ.get("RUSTAIN_TUI_BINARY")
    if override:
        named = Path(override).resolve()
        if not named.is_file():
            pytest.fail(f"Explicit RUSTAIN_TUI_BINARY is not a file: {named}")
        return
    result = subprocess.run(
        ["cargo", "build"],
        cwd=PROJECT_ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        pytest.fail(f"cargo build failed:\n{result.stderr}")
    if not BINARY.exists():
        pytest.fail(f"Binary not at {BINARY}")


@pytest.fixture
def tui(build_binary):
    """Provide a fresh RustainTUI instance (auto-cleanup).

    The TUI starts with --new (fresh conversation) and uses a
    temporary workspace so tests are isolated from each other.
    """
    harness = RustainTUI(fresh=True, build=False)
    harness.start()
    yield harness
    harness.stop()


@pytest.fixture
def tui_monitor(build_binary):
    """Provide a fresh RustainTUI with the read-only monitor column showing.

    Story 21.7: the column is a plain toggle (``Ctrl+X w``, wide terminals only;
    the harness default is 130 columns), never a config setting, so the fixture
    starts a default session and toggles it on once the screen is up, waiting
    structurally for the column's own box title (``┌Monitor · <tab>``).
    """
    tmp = tempfile.TemporaryDirectory(prefix="rustain_monitor_test_")
    ws = Path(tmp.name)
    allow_list = ["Read", "Write", "Edit", "Bash", "Glob", "Grep"]
    config_dir = ws / ".rustain"
    config_dir.mkdir(parents=True, exist_ok=True)
    (config_dir / "config.toml").write_text(
        "[permissions]\n"
        f"always_tools = {json.dumps(allow_list)}\n"
    )
    harness = RustainTUI(fresh=True, build=False, workspace=ws, allowed_tools=allow_list)
    harness.start()
    try:
        harness.send(CTRL_X)
        harness.wait_for_screen("[Esc] Cancel", timeout=3.0)
        harness.send("w")
        assert harness.wait_for_screen("┌Monitor · ", timeout=5.0), (
            f"the monitor column did not open after Ctrl+X w. Screen:\n{harness.get_screen_text()}"
        )
        yield harness
    finally:
        harness.stop()
        tmp.cleanup()


@pytest.fixture
def tui_in_project(build_binary):
    """Provide a RustainTUI running inside the actual project workspace.

    Use this when tests need the real .env, CLAUDE.md, or existing
    session data.  Mutations (file writes, session creation) happen
    in the REAL workspace — use sparingly and clean up after.
    """
    harness = RustainTUI(fresh=True, build=False, workspace=PROJECT_ROOT)
    harness.start()
    yield harness
    harness.stop()


@pytest.fixture
def tui_strict(build_binary):
    """Provide a RustainTUI with NO AlwaysAllow rules.

    Like ``tui`` but the temp workspace's settings.json only contains
    safe (read-only) tools.  Use this to test permission prompts for
    Standard/Elevated tools like Bash, Write, Edit.
    """
    harness = RustainTUI(fresh=True, build=False, allowed_tools=["Read", "Glob", "Grep"])
    harness.start()
    yield harness
    harness.stop()


@pytest.fixture
def tui_write_only(build_binary):
    """Provide a RustainTUI that only auto-allows Read/Write (no Bash/Edit).

    Use this for rewind/snapshot tests where the model must use the Write
    tool so that file snapshots are created.  Bash bypasses snapshotting.
    """
    harness = RustainTUI(fresh=True, build=False, allowed_tools=["Read", "Write", "Glob", "Grep"])
    harness.start()
    yield harness
    harness.stop()


@pytest.fixture(autouse=True)
def _reset_tui_state(request):
    """After each test, send Esc to close any open overlays and return to
    a known state.  Only applies to tests that used a ``tui`` or
    ``tui_in_project`` fixture.

    The fixture value is captured *before* yield (during setup) so it is
    still available during teardown — after the ``tui`` fixture's own
    finalizer has run, ``request.getfixturevalue()`` raises AssertionError.
    """
    tui_fixtures = {"tui", "tui_monitor", "tui_in_project", "tui_strict"}
    active = tui_fixtures.intersection(request.fixturenames)
    tui_instance = None
    if active:
        try:
            tui_instance = request.getfixturevalue(next(iter(active)))
        except Exception:
            pass
    yield
    if tui_instance is None:
        return
    try:
        from keys import ESC
        for _ in range(3):
            tui_instance.send(ESC)
        tui_instance.wait_for_screen("Ready", timeout=2.0)
    except Exception:
        pass


@pytest.fixture
def tmp_path():
    """A scratch directory under the runner's home, not /tmp.

    The product refuses operator configuration (the per-user config directory under a
    test's isolated HOME, a config file) that lies where the agent's tools can write, and
    ``/tmp`` is such a root: a scratch HOME or config dir there ends startup with exit 2.
    """
    import shutil

    path = Path(tempfile.mkdtemp(prefix=".rtt_", dir=Path.home()))
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


# Several drivers keep the operator config directory next to the workspace or under /tmp.
# The product refuses an operator config that the agent's tools can write, so every child a
# test spawns is handed a private copy of such a directory (taken at spawn time, so the
# config the test just wrote is in it), held under the runner's home.
# These capture drivers ask for scratch roots in /tmp; they get them under the home too.
_TMP_ROOTED_DRIVERS = {
    "test_story_19_19_act2_consultation",
    "test_story_19_21_act1_distribution",
    "test_story_19_21b_conflict_flag",
}


def _relocate_config(env, cwd):
    if not env or not env.get("RUSTAIN_CONFIG_DIR"):
        return env
    path = Path(env["RUSTAIN_CONFIG_DIR"])
    roots = [Path(cwd or os.getcwd()), Path("/tmp")]
    if env.get("TMPDIR"):
        roots.append(Path(env["TMPDIR"]))
    if any(path.resolve().is_relative_to(root.resolve()) for root in roots):
        env = dict(env)
        env["RUSTAIN_CONFIG_DIR"] = harness.operator_config_copy(path)
    return env


@pytest.fixture(autouse=True)
def _scratch_tempdir_under_home(monkeypatch):
    """Default temp directories live under the runner's home, not /tmp.

    A scratch HOME, config directory or workspace created with ``tempfile`` defaults would
    otherwise sit in /tmp, a root the agent's tools can write, where the product refuses an
    operator config and a per-user config directory. Explicit ``dir=`` arguments are kept.
    """
    import shutil

    scratch = Path(tempfile.mkdtemp(prefix=".rts_", dir=Path.home()))
    monkeypatch.setattr(tempfile, "tempdir", str(scratch))
    try:
        yield scratch
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


@pytest.fixture(autouse=True)
def _operator_config_outside_agent_roots(request, monkeypatch):
    import pexpect

    real_popen_init = subprocess.Popen.__init__
    real_spawn_init = pexpect.spawn.__init__

    def popen_init(self, *args, **kwargs):
        if kwargs.get("env"):
            kwargs["env"] = _relocate_config(kwargs["env"], kwargs.get("cwd"))
        real_popen_init(self, *args, **kwargs)

    def spawn_init(self, *args, **kwargs):
        if kwargs.get("env"):
            kwargs["env"] = _relocate_config(kwargs["env"], kwargs.get("cwd"))
        real_spawn_init(self, *args, **kwargs)

    monkeypatch.setattr(subprocess.Popen, "__init__", popen_init)
    monkeypatch.setattr(pexpect.spawn, "__init__", spawn_init)
    if request.module.__name__.rsplit(".", 1)[-1] in _TMP_ROOTED_DRIVERS:
        real_mkdtemp = tempfile.mkdtemp

        def mkdtemp(suffix=None, prefix=None, dir=None):
            if dir is not None and str(dir) == "/tmp":
                dir = str(Path.home())
            return real_mkdtemp(suffix, prefix, dir)

        monkeypatch.setattr(tempfile, "mkdtemp", mkdtemp)


@pytest.fixture
def workspace(tmp_path):
    """Provide a temporary workspace directory (no TUI, for unit-style helpers)."""
    return tmp_path


# ── MCP fixtures (Epic 9) ────────────────────────────────────────────────────

MCP_FIXTURE = Path(__file__).parent / "fixtures" / "mcp_fixture.py"


def _write_test_mcp_profile(config_dir: Path, profile_name: str = "tests-mcp") -> None:
    """Write a profile that selects the composite tools adapter so workspace
    .claude/mcp.json is honored. Default 'coding' profile uses 'builtin-full'
    which short-circuits MCP loading entirely.
    """
    profiles_dir = config_dir / "profiles"
    profiles_dir.mkdir(parents=True, exist_ok=True)
    (profiles_dir / f"{profile_name}.toml").write_text(
        f'name = "{profile_name}"\n'
        'description = "Test profile — composite tools adapter for MCP E2E tests."\n'
        'extends = "coding"\n'
        "\n"
        "[tools]\n"
        'adapter = "composite"\n'
    )


def _write_mcp_json(
    workspace_path: Path,
    servers: dict[str, dict] | None = None,
    *,
    server_name: str = "echo",
    server_env: dict[str, str] | None = None,
) -> Path:
    """Write ``.claude/mcp.json`` under the workspace.

    When ``servers`` is None, registers a single stdio server (``server_name``)
    pointing at the local Python fixture with optional env overrides.
    """
    claude_dir = workspace_path / ".claude"
    claude_dir.mkdir(parents=True, exist_ok=True)
    if servers is None:
        spec: dict = {
            "command": sys.executable,
            "args": [str(MCP_FIXTURE)],
        }
        if server_env:
            spec["env"] = server_env
        servers = {server_name: spec}
    path = claude_dir / "mcp.json"
    path.write_text(json.dumps({"mcpServers": servers}, indent=2))
    return path


@pytest.fixture
def tui_with_mcp(build_binary, request):
    """Provide a RustainTUI wired to the local stdio MCP fixture server.

    Behavior:
      * Workspace is an isolated temp dir (auto-cleaned).
      * ``.claude/mcp.json`` registers the ``echo`` server (overridable via
        ``request.param``) pointing at ``tests_tui/fixtures/mcp_fixture.py``.
      * A ``tests-mcp`` profile is written into ``RUSTAIN_CONFIG_DIR/profiles/``
        with ``[tools] adapter = "composite"`` so the workspace MCP config is
        actually loaded (the default ``coding`` profile uses ``builtin-full``).
      * ``RUSTAIN_PROFILE=tests-mcp`` is injected via ``env_overrides``.
      * Permissions: only Read/Glob/Grep are pre-allowed — MCP tools always
        prompt by default so tests can drive the approval flow.

    Parametrize with ``@pytest.mark.parametrize("tui_with_mcp", [{...}], indirect=True)``
    where the dict can contain:
      * ``servers``: full ``mcpServers`` dict (overrides default echo server)
      * ``server_env``: env vars for the spawned fixture (e.g. ``FAKE_MCP_DROP_AFTER_MS``)
      * ``server_name``: name registered in mcp.json (default ``echo``)
      * ``allowed_tools``: override the auto-allow list
    """
    param = getattr(request, "param", {}) or {}
    servers = param.get("servers")
    server_env = param.get("server_env")
    server_name = param.get("server_name", "echo")
    allowed_tools = param.get("allowed_tools", ["Read", "Glob", "Grep"])

    tmp = tempfile.TemporaryDirectory(prefix="rustain_mcp_test_")
    ws = Path(tmp.name)

    # Workspace MCP config
    _write_mcp_json(ws, servers=servers, server_name=server_name, server_env=server_env)

    # Profile that selects composite tools adapter
    config_dir = ws / ".rustain"
    config_dir.mkdir(parents=True, exist_ok=True)
    _write_test_mcp_profile(config_dir, profile_name="tests-mcp")
    # Pre-create config.toml (RustainTUI.start only auto-creates it when missing) so the
    # permissions block and the provider blocks below are ours. Story 21.7: no layout or
    # density setting exists any more; panel tests open the hub's frames by chord.
    #
    # Also registers an `anthropic` provider from env-var auth so live-LLM
    # tests can actually talk to a model. The user's ~/.config/rustain
    # config.toml is merged BEFORE our workspace config; without an explicit
    # `[provider.anthropic]` block here, only the user's `[provider.openrouter]`
    # would be present, which fails to construct in the default test build
    # (`openai` feature not enabled). Setting enabled=false on openrouter
    # overrides the user's inherited config so it doesn't poison the registry.
    config_toml = config_dir / "config.toml"
    config_toml.write_text(
        "[permissions]\n"
        f"always_tools = {json.dumps(allowed_tools)}\n"
        "\n"
        "# Disable any user-inherited openrouter provider — the default test\n"
        "# build is missing the openai feature so it can't construct.\n"
        "[provider.openrouter]\n"
        "enabled = false\n"
        "provider_id = \"openrouter\"\n"
        "model_id = \"unused\"\n"
        "api_key_env = \"OPENROUTER_API_KEY\"\n"
        "\n"
        "# Register the anthropic provider from env-var auth. The harness\n"
        "# already loads ANTHROPIC_AUTH_TOKEN / ANTHROPIC_API_KEY from .env\n"
        "# into the spawned process env.\n"
        "[provider.anthropic]\n"
        "provider_id = \"anthropic\"\n"
        "model_id = \"glm-4.7\"\n"
        "api_key_env = \"ANTHROPIC_AUTH_TOKEN\"\n"
        "enabled = true\n"
        "kind = \"anthropic\"\n"
    )

    harness = RustainTUI(
        fresh=True,
        build=False,
        workspace=ws,
        allowed_tools=allowed_tools,
        env_overrides={"RUSTAIN_PROFILE": "tests-mcp"},
    )
    harness.start()
    try:
        yield harness
    finally:
        harness.stop()
        tmp.cleanup()



def _write_subagent_profile(config_dir: Path, profile_name: str = "tests-subagent") -> None:
    """Write a profile selecting the composite tools adapter so the
    SubagentProvider (and therefore the `task` tool) is registered. The default
    'coding' profile uses 'builtin-full' which short-circuits subagent dispatch.
    """
    profiles_dir = config_dir / "profiles"
    profiles_dir.mkdir(parents=True, exist_ok=True)
    (profiles_dir / f"{profile_name}.toml").write_text(
        f'name = "{profile_name}"\n'
        'description = "Test profile — composite tools adapter for subagent E2E tests."\n'
        'extends = "coding"\n'
        "\n"
        "[tools]\n"
        'adapter = "composite"\n'
    )
