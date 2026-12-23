"""Story 19.26 `gate J10`: the J10 scene capture — seven acts and Resolution across eight persona hosts.

Composition only. Eight real daemons and eight real attached terminals on one host, a deterministic
local model provider, the product's own front doors. The scripted dialogue is never the witness:
journals, team logs, painted screens, thread pulls, the HTTP ledger and the request log are.
Capture publishes only when `RUSTAIN_J10_PUBLISH_DIR` names a directory; otherwise the receipt stays
in the run's scratch root and is printed (`J10_RECEIPT=`).
"""
from __future__ import annotations

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import tempfile
import uuid

import pytest

import harness
import j10_scene_capture as J10

pytestmark = [pytest.mark.a2a_binary]


@pytest.mark.timeout(2700)
def test_gate_j10_scene_capture_80x24(monkeypatch):
    binary_name = os.environ.get("RUSTAIN_TUI_BINARY")
    assert binary_name, "gate J10 requires an explicitly built a2a binary, not a fallback or skip"
    binary = Path(binary_name).resolve()
    assert binary.is_file(), binary
    client_name = os.environ.get("RUSTAIN_TUI_CLIENT_BINARY")
    client = Path(client_name).resolve() if client_name else None
    monkeypatch.setenv("RUSTAIN_TUI_BINARY", str(binary))
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    run_id = f"{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%S%fZ')}-{uuid.uuid4().hex}"
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix=f"r19-26-{run_id[:15]}-"))
    info = J10.binary_identity(binary, client)   # hashed before anything launches
    world = J10.World(binary, 80, 24, root, client_binary=client)
    passed = False
    try:
        world.prepare(team_policy=J10.TEAM_POLICY)
        rec = J10.Recorder(run_id, "80x24")
        scene = J10.Scene(world, rec, json.loads(J10.SCENE.read_text()))
        scene.boot()
        scene.act1()
        scene.boot_verify()
        scene.act2()
        scene.act3()
        scene.act4()
        scene.act5()
        scene.act6()
        scene.act7()
        scene.resolution()
        scene.run_controls()
        sources = {name: J10.sha256_path(Path(__file__).parent / name)
                   for name in ("j10_scene_capture.py", "test_story_19_26_j10_scene.py")}
        run = J10.RunIdentity(run_id, root, world.data_root, binary, "80x24", 80, 24, J10.SCENE, sources)
        after = J10.binary_identity(binary, client)
        for field in ("daemon_sha256", "client_sha256", "bytes"):
            assert after[field] == info[field], f"{field} changed during the run"
        publish = os.environ.get("RUSTAIN_J10_PUBLISH_DIR")
        out_root = Path(publish) if publish else Path(tempfile.gettempdir()) / "j10-19-26-receipts"
        out_root.mkdir(parents=True, exist_ok=True)
        receipt = J10.publish_receipt(world, rec, scene, run, info, out_root)
        print(f"J10_RECEIPT={receipt}", flush=True)
        passed = True
    finally:
        world.close()
        if passed and not os.environ.get("RUSTAIN_J10_KEEP_ROOT"):
            shutil.rmtree(root, ignore_errors=True)
