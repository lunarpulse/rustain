"""Story 4-5: History Import CLI.

Tests the `rustain migrate --from claude-code` subcommand.
These are subprocess-level tests — no full TUI required.
Coverage gap tests for Epic 4 — part of Story 5-0 contract test upgrade.
"""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import uuid
from pathlib import Path

from harness import PROTECTED_DATA_PARENT, _resolve_binary


# ── Helpers ─────────────────────────────────────────────────────────────────

def _make_claude_code_project(root: Path) -> Path:
    """Create a minimal fake Claude Code projects directory.

    Layout:  root/{workspace_hash}/{session_uuid}.jsonl
    Returns the root path.
    """
    import hashlib
    workspace_hash = hashlib.sha256(b"test-workspace").hexdigest()[:16]
    session_uuid = str(uuid.uuid4())

    session_dir = root / workspace_hash
    session_dir.mkdir(parents=True)

    lines = []
    lines.append(json.dumps({
        "type": "user",
        "uuid": str(uuid.uuid4()),
        "timestamp": "2026-04-01T10:00:00Z",
        "message": {
            "role": "user",
            "content": "Hello from import test",
        },
    }))
    lines.append(json.dumps({
        "type": "assistant",
        "uuid": str(uuid.uuid4()),
        "timestamp": "2026-04-01T10:00:05Z",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "Hello! This is a migrated response."}],
        },
    }))

    (session_dir / f"{session_uuid}.jsonl").write_text("\n".join(lines) + "\n")
    return root


# ── Protected external session store (D-44 / 23-1) ──────────────────────────
#
# Sessions live under `$RUSTAIN_DATA_DIR/session-stores/v1/<key>/sessions/`, not
# in `{workspace}/.claude/sessions`. The sandbox's writable roots are the
# workspace and /tmp/$TMPDIR, and the store rejects unsupported filesystems, so
# the fixture uses the test runner's home, outside both the synthetic
# workspace and /tmp.


def _data_root() -> tempfile.TemporaryDirectory:
    """Unique private data root in the test runner's home; removed on exit."""
    return tempfile.TemporaryDirectory(prefix=".rustain_import_data_", dir=PROTECTED_DATA_PARENT)


def _cli_env(data_dir: str) -> dict[str, str]:
    env = dict(os.environ)
    env["RUSTAIN_DATA_DIR"] = data_dir
    return env


def _stored_sessions(data_dir: str) -> list[tuple[Path, str]]:
    """(bucket, session id) for each stored session, flat or directory layout."""
    found: list[tuple[Path, str]] = []
    for bucket in sorted((Path(data_dir) / "session-stores" / "v1").glob("*")):
        sessions = bucket / "sessions"
        if not sessions.is_dir():
            continue
        for entry in sorted(sessions.iterdir()):
            if entry.is_file() and entry.name.endswith(".meta.json"):
                found.append((bucket, entry.name[: -len(".meta.json")]))
            elif entry.is_dir() and (entry / "conversation.json").is_file():
                found.append((bucket, entry.name))
    return found


def _assert_no_workspace_legacy_store(ws_dir: str) -> None:
    legacy = Path(ws_dir) / ".claude" / "sessions"
    assert not legacy.exists(), (
        f"import must not create a workspace legacy store, found: {list(legacy.iterdir())}"
    )


# ── Tests ────────────────────────────────────────────────────────────────────

class TestMigrateCliSubcommand:
    """rustain migrate --from claude-code runs and imports sessions."""

    def test_migrate_dry_run_discovers_session(self):
        """--dry-run mode discovers the fake session without persisting anything."""
        with tempfile.TemporaryDirectory(prefix="rustain_import_src_") as src_dir, \
             tempfile.TemporaryDirectory(prefix="rustain_workspace_") as ws_dir, \
             _data_root() as data_dir:

            _make_claude_code_project(Path(src_dir))

            result = subprocess.run(
                [str(_resolve_binary()[0]), "migrate", "--from", "claude-code",
                 "--path", src_dir, "--dry-run"],
                cwd=ws_dir,
                env=_cli_env(data_dir),
                capture_output=True,
                text=True,
                timeout=30,
            )

            assert result.returncode == 0, (
                f"migrate --dry-run should succeed\nstdout: {result.stdout}\nstderr: {result.stderr}"
            )
            output = result.stdout + result.stderr
            assert any(
                word in output.lower()
                for word in ("found", "session", "conversation", "dry run", "import")
            ), f"Dry run output should describe discovered sessions:\n{output}"
            assert "dry run" in output.lower(), (
                f"Dry run output should explicitly mention 'dry run':\n{output}"
            )

            # Dry run persists no session anywhere: not in the external store,
            # not in the workspace legacy location.
            stored = _stored_sessions(data_dir)
            assert stored == [], f"Dry run must not persist sessions, found: {stored}"
            _assert_no_workspace_legacy_store(ws_dir)

    def test_migrate_yes_imports_session_and_creates_files(self):
        """--yes flag auto-confirms import — the session lands in the external store."""
        with tempfile.TemporaryDirectory(prefix="rustain_import_src_") as src_dir, \
             tempfile.TemporaryDirectory(prefix="rustain_workspace_") as ws_dir, \
             _data_root() as data_dir:

            _make_claude_code_project(Path(src_dir))

            result = subprocess.run(
                [str(_resolve_binary()[0]), "migrate", "--from", "claude-code",
                 "--path", src_dir, "--yes"],
                cwd=ws_dir,
                env=_cli_env(data_dir),
                capture_output=True,
                text=True,
                timeout=30,
            )

            assert result.returncode == 0, (
                f"migrate --yes should succeed\nstdout: {result.stdout}\nstderr: {result.stderr}"
            )
            output = result.stdout + result.stderr
            assert "Imported" in output, (
                f"Output should confirm sessions were imported:\n{output}"
            )
            assert "1" in output, "Should report 1 imported conversation"

            # Exactly one workspace bucket with exactly one session, outside the workspace.
            stored = _stored_sessions(data_dir)
            assert len(stored) == 1, (
                f"Exactly 1 session should exist in the external store after import, found: {stored}"
            )
            bucket, _session_id = stored[0]
            assert bucket.parent == Path(data_dir) / "session-stores" / "v1"
            assert (bucket / "sessions").is_dir()
            _assert_no_workspace_legacy_store(ws_dir)

    def test_migrate_unknown_source_exits_nonzero(self):
        """Unknown --from exits with the generic failure code."""
        with tempfile.TemporaryDirectory(prefix="rustain_workspace_") as ws_dir, \
             _data_root() as data_dir:
            result = subprocess.run(
                [str(_resolve_binary()[0]), "migrate", "--from", "nonexistent-tool"],
                cwd=ws_dir,
                env=_cli_env(data_dir),
                capture_output=True,
                text=True,
                timeout=15,
            )

            assert result.returncode == 1, result.returncode

    def test_migrate_idempotent_second_import_skips_duplicates(self):
        """Running migrate twice imports 0 new sessions on the second run."""
        with tempfile.TemporaryDirectory(prefix="rustain_import_src_") as src_dir, \
             tempfile.TemporaryDirectory(prefix="rustain_workspace_") as ws_dir, \
             _data_root() as data_dir:

            _make_claude_code_project(Path(src_dir))

            common_args = [
                str(_resolve_binary()[0]), "migrate", "--from", "claude-code",
                "--path", src_dir, "--yes",
            ]
            env = _cli_env(data_dir)

            # First import
            r1 = subprocess.run(
                common_args, cwd=ws_dir, env=env, capture_output=True, text=True, timeout=30
            )
            assert r1.returncode == 0, f"First migrate should succeed:\n{r1.stdout}\n{r1.stderr}"

            files_after_first = _stored_sessions(data_dir)
            assert len(files_after_first) == 1, (
                f"First import should store exactly 1 session, found: {files_after_first}"
            )

            r2 = subprocess.run(
                common_args, cwd=ws_dir, env=env, capture_output=True, text=True, timeout=30
            )
            assert r2.returncode == 0, (
                f"Second migrate should succeed:\n{r2.stdout}\n{r2.stderr}"
            )
            output2 = r2.stdout + r2.stderr
            assert any(
                word in output2
                for word in ("0 new", "already imported", "Skipped", "skipped")
            ), f"Second import should report skipped/duplicate:\n{output2}"

            files_after_second = _stored_sessions(data_dir)
            assert files_after_first == files_after_second, (
                f"Second import should not create new session files. "
                f"Before: {files_after_first}, After: {files_after_second}"
            )
            _assert_no_workspace_legacy_store(ws_dir)
