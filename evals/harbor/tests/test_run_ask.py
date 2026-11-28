import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

RUNNER = Path(__file__).resolve().parents[1] / "rustain_harbor" / "run-ask.sh"
SECRET = "sk-test-0123456789abcdef"

# A `rustain` that leaks its key the way an agent's `env` call does: into the
# stream, the saved session and stderr.
STUB_RUSTAIN = r"""#!/bin/sh
printf '%s\n' "$@" > "$(dirname "$0")/argv"
printf '{"type":"tool_result","content":"HOME=/root DEEPSEEK_API_KEY=%s PATH=/bin"}\n' "$DEEPSEEK_API_KEY"
bucket=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
store="$RUSTAIN_DATA_DIR/session-stores/v1/$bucket/sessions"
mkdir -p "$store/s1" "$store/.rustain-authority"
printf '{"content":"DEEPSEEK_API_KEY=%s"}\n' "$DEEPSEEK_API_KEY" > "$store/s1/conversation.json"
printf '{"content":"DEEPSEEK_API_KEY=%s"}\n' "$DEEPSEEK_API_KEY" > "$store/s2.meta.json"
printf 'internal state\n' > "$store/.rustain-authority/s1.lock"
printf 'unrelated trial data\n' > "$RUSTAIN_DATA_DIR/unrelated.txt"
echo "warning: key=$DEEPSEEK_API_KEY" >&2
printf '%s\n' "$RUSTAIN_DATA_DIR" > "$(dirname "$0")/trial-data"
exit "${STUB_EXIT:-0}"
"""


@pytest.fixture
def run(tmp_path):
    """Runs the runner in a fresh workspace with the stub on PATH; the key is
    handed over as a file, as the adapter does."""
    workspace, logs, bin_dir = tmp_path / "ws", tmp_path / "logs", tmp_path / "bin"
    for directory in (workspace, logs, bin_dir):
        directory.mkdir()
    stub = bin_dir / "rustain"
    stub.write_text(STUB_RUSTAIN)
    stub.chmod(0o755)
    instruction = tmp_path / "instruction.txt"
    instruction.write_text("fix the build")
    key_file = tmp_path / "api-key"
    key_file.write_text(SECRET)

    def invoke(runner=RUNNER, **extra_env):
        return subprocess.run(
            ["bash", str(runner), str(logs), str(instruction)],
            cwd=workspace,
            env={
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "RUSTAIN_HARBOR_KEY_ENV": "DEEPSEEK_API_KEY",
                "RUSTAIN_HARBOR_KEY_FILE": str(key_file),
                **extra_env,
            },
            capture_output=True,
            text=True,
        )

    invoke.workspace, invoke.logs, invoke.key_file = workspace, logs, key_file
    invoke.argv = bin_dir / "argv"
    invoke.data_path = bin_dir / "trial-data"
    return invoke


def test_ask_runs_without_rustain_sandbox_and_without_a_cost_limit_by_default(run):
    assert run().returncode == 0
    assert run.argv.read_text().splitlines() == [
        "ask",
        "--yolo",
        "--sandbox-adapter",
        "noop",
        "--output-format",
        "stream-json",
        "fix the build",
    ]


def test_max_cost_reaches_ask(run):
    assert run(RUSTAIN_HARBOR_MAX_COST="0.46").returncode == 0
    argv = run.argv.read_text().splitlines()
    assert argv[argv.index("--max-cost") + 1] == "0.46"
    assert argv[-1] == "fix the build"


def test_provider_key_never_reaches_the_collected_logs(run):
    result = run()

    assert result.returncode == 0
    collected = {p: p.read_text() for p in run.logs.rglob("*") if p.is_file()}
    assert not [p for p, text in collected.items() if SECRET in text]
    assert SECRET not in result.stderr
    # The stub saw the key, so it was read from the file, which is then gone.
    stream_event = json.loads(collected[run.logs / "rustain.stream.jsonl"])
    assert stream_event["content"] == (
        "HOME=/root DEEPSEEK_API_KEY=[redacted:DEEPSEEK_API_KEY] PATH=/bin"
    )
    assert "[redacted:DEEPSEEK_API_KEY]" in collected[
        run.logs / "sessions" / "s1" / "conversation.json"
    ]
    assert "[redacted:DEEPSEEK_API_KEY]" in collected[
        run.logs / "sessions" / "s2.meta.json"
    ]
    assert not run.key_file.exists()
    assert not (run.workspace / ".claude").exists()
    assert not (run.logs / "sessions" / ".rustain-authority").exists()
    assert not (run.logs / "unrelated.txt").exists()


def test_sessions_already_in_the_workspace_stay_there(run):
    earlier = run.workspace / ".claude" / "sessions" / "earlier"
    earlier.mkdir(parents=True)
    (earlier / "conversation.json").write_text('{"content":"kept"}\n')

    result = run()

    assert result.returncode == 0
    assert (earlier / "conversation.json").read_text() == '{"content":"kept"}\n'
    assert not (run.workspace / ".claude" / "sessions" / "s1").exists()
    assert (run.logs / "sessions" / "s1" / "conversation.json").is_file()
    assert not (run.logs / "sessions" / "earlier").exists()


@pytest.mark.parametrize(("ask_exit", "expected"), [(0, 3), (9, 9)])
def test_failed_collection_retains_only_redacted_recovery(run, ask_exit, expected):
    # A file where the sessions directory should go makes the copy fail.
    (run.logs / "sessions").write_text("in the way")

    result = run(STUB_EXIT=str(ask_exit))
    assert result.returncode == expected
    assert "artifact collection incomplete" in result.stderr
    assert SECRET not in result.stderr
    line = next(line for line in result.stderr.splitlines() if "retained at " in line)
    retained = Path(line.split("retained at ", 1)[1])
    assert retained.parent == Path("/dev/shm") and retained.name.startswith("rustain-recovery.")
    try:
        for path in (retained / "s1" / "conversation.json", retained / "s2.meta.json"):
            text = path.read_text()
            assert SECRET not in text and "[redacted:DEEPSEEK_API_KEY]" in text
        assert not Path(run.data_path.read_text().strip()).exists()
        assert not (run.workspace / ".claude").exists()
    finally:
        shutil.rmtree(retained)


def test_collector_startup_failure_publishes_no_raw_logs(run, tmp_path):
    runner = tmp_path / RUNNER.name
    shutil.copyfile(RUNNER, runner)
    result = run(runner=runner)
    assert result.returncode == 3
    assert SECRET not in result.stderr
    assert not list(run.logs.iterdir())
    assert not Path(run.data_path.read_text().strip()).exists()
