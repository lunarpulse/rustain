"""Story 19.26 AC6: the checker fails closed. Controls run on scratch COPIES of the canonical receipt."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

import j10_scene_capture as J10

HERE = Path(__file__).parent


def _canonical() -> Path:
    override = os.environ.get("RUSTAIN_J10_RECEIPT")
    if override:
        return Path(override)
    found = sorted((HERE / "journeys/j10/receipts").glob("19-26-80x24-*"))
    assert len(found) == 1, f"exactly one canonical J10 scene receipt must be committed, found {found}"
    return found[0]


@pytest.fixture()
def copy(tmp_path):
    target = tmp_path / "receipt"
    shutil.copytree(_canonical(), target)
    return target


def _persona(copy: Path, alias: str):
    path = copy / "personas" / f"{alias}.json"
    return path, json.loads(path.read_text())


def _save(copy: Path, alias: str, path: Path, document: dict):
    """Rewrite a persona file AND its indexed digest, so only the semantic defect is under test."""
    path.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    index["personas"][alias]["sha256"] = J10.sha256_path(path)
    index_path.write_text(json.dumps(index, indent=2, ensure_ascii=False) + "\n")


def test_canonical_receipt_passes_and_states_its_scope():
    receipt = _canonical()
    assert J10.check_receipt(receipt) == []
    index = json.loads((receipt / "index.json").read_text())
    assert index["verdict"]["title"] == "the J10 scene capture"
    assert index["viewport"] == "80x24" and index["binary"]["release_tag_claim"] is False
    assert sorted(index["personas"]) == sorted(J10.ROSTER)
    assert all(p["screens"] > 0 for p in index["personas"].values())


def test_missing_required_recipient_witness_is_rejected_naming_the_beat(copy):
    path, document = _persona(copy, "marcus-arch")
    boot = document["beats"]["boot"]["witnesses"]
    kept = [x for x in boot if x["key"] != "scene_message_received_once"]
    assert len(kept) == len(boot) - 1
    document["beats"]["boot"]["witnesses"] = kept
    _save(copy, "marcus-arch", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL boot:") and "marcus-arch/scene_message_received_once" in p for p in problems), problems
    result = subprocess.run([sys.executable, str(HERE / "j10_scene_capture.py"), "check", str(copy)],
                            capture_output=True, text=True, cwd=HERE)
    assert result.returncode != 0 and "FAIL boot:" in result.stdout and "PASS" not in result.stdout


def test_another_runs_artifact_is_rejected_as_mismatched(copy):
    path, document = _persona(copy, "tom-dev")
    other = "20200101T000000000000Z-" + "0" * 32
    document["identity"]["run_id"] = other
    for beat in document["beats"].values():
        for bucket in ("witnesses", "negatives"):
            for item in beat[bucket]:
                item["run"] = other
    _save(copy, "tom-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any("persona:tom-dev" in p and "run_id" in p for p in problems), problems
    assert any(p.startswith("FAIL act5-bug:") and "belongs to run" in p for p in problems), problems


def test_witness_value_that_no_longer_meets_its_expectation_is_rejected(copy):
    path, document = _persona(copy, "marcus-arch")
    row = next(x for x in document["beats"]["boot"]["witnesses"] if x["key"] == "scene_message_received_once")
    row["value"] = 2
    _save(copy, "marcus-arch", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL boot:") and "scene_message_received_once" in p and "violates" in p for p in problems), problems


def test_a_beat_resting_only_on_scripted_dialogue_is_rejected(copy):
    for alias in J10.ROSTER:
        path, document = _persona(copy, alias)
        for item in document["beats"].get("act2-adr-edit", {}).get("witnesses", []):
            item["kind"] = "scripted"
        _save(copy, alias, path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act2-adr-edit:") and "not a product-observed witness" in p for p in problems), problems
    assert any(p.startswith("FAIL act2-adr-edit:") and "solely scripted" in p for p in problems), problems


def test_missing_negative_control_is_rejected(copy):
    path, document = _persona(copy, "aisha-dev")
    for beat in document["beats"].values():
        beat["negatives"] = [x for x in beat["negatives"] if x["key"] != "adr_not_disclosed_to_unaddressed"]
    _save(copy, "aisha-dev", path, document)
    # aisha received the ADR, so the control lives on others; remove it where it exists.
    for alias in J10.ROSTER:
        path, document = _persona(copy, alias)
        for beat in document["beats"].values():
            beat["negatives"] = [x for x in beat["negatives"] if x["key"] != "adr_not_disclosed_to_unaddressed"]
        _save(copy, alias, path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act2-adr-fanout:") and "adr_not_disclosed_to_unaddressed" in p for p in problems), problems


def test_cross_host_correlation_must_agree(copy):
    path, document = _persona(copy, "lena-po")
    row = next(x for x in document["beats"]["act1-acks"]["witnesses"] if x["key"] == "board_item_jun-dev")
    row["value"] = "ri_not_the_item_jun_received"
    _save(copy, "lena-po", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act1-acks:") and "do not agree" in p for p in problems), problems


def test_unsanitized_location_or_credential_is_rejected(copy):
    screen = next((copy / "screens").rglob("*.screen.txt"))
    screen.write_text(screen.read_text() + "\n/home/someone/.config/rustain\n")
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL sanitize:") for p in problems), problems


def test_verdict_must_delimit_what_it_does_not_claim(copy):
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    index["verdict"]["statement"] = "The J10 demo passed."
    index["verdict"]["unsupported"] = []
    index["binary"]["release_tag_claim"] = True
    index_path.write_text(json.dumps(index, indent=2) + "\n")
    problems = J10.check_receipt(copy)
    joined = "\n".join(problems)
    assert "verdict does not say 'the J10 scene capture'" in joined
    assert "unsupported PRD capabilities are not delimited" in joined
    assert "relabelled as a release" in joined


def test_carried_conflict_witness_cannot_pose_as_this_runs_delivery(copy):
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    index["carried_witnesses"]["conflict"]["run"] = index["run_id"]
    index_path.write_text(json.dumps(index, indent=2) + "\n")
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act3-carried-conflict:") and "presented as this run's delivery" in p for p in problems), problems
