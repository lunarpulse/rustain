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


@pytest.fixture(scope="session", autouse=True)
def build_binary():
    """Receipt controls launch no Rust binary and need no cargo bootstrap."""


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
    assert any(p.startswith("FAIL act2-adr-edit:") and "pinned kind, predicate or derivation" in p for p in problems), problems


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


# ── Artifact-level controls: mutate the retained evidence, not the summary rows ────────────────


def _reindex_ledger(copy: Path, ledger: dict):
    path = copy / "http-ledger.json"
    path.write_text(json.dumps(ledger, indent=1) + "\n")
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    index["http_ledger"]["sha256"] = J10.sha256_path(path)
    index_path.write_text(json.dumps(index, indent=2, ensure_ascii=False) + "\n")


def test_deleted_http_ledger_is_rejected(copy):
    (copy / "http-ledger.json").unlink()
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL boot:") and "http-ledger.json is missing" in p for p in problems), problems


def test_duplicate_post_in_the_ledger_is_rejected_even_with_a_fresh_digest(copy):
    ledger = json.loads((copy / "http-ledger.json").read_text())
    rows = [r for r in ledger["marcus-arch"] if r.get("method") == "POST" and r.get("text_sha256")]
    ledger["marcus-arch"].append(dict(rows[0], sequence=10_000))
    _reindex_ledger(copy, ledger)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL boot:") and "scene_message_posted_once" in p and "retained artifacts" in p for p in problems), problems
    assert any("delivery_reconciled" in p for p in problems), problems


def test_arrival_removed_from_a_journal_is_rejected_even_with_a_fresh_digest(copy):
    path, document = _persona(copy, "marcus-arch")
    rows = document["journal"]["recipient_item_received"]
    document["journal"]["recipient_item_received"] = [r for r in rows if "J10-ACT1-STORY-LIST" not in r["content"]]
    _save(copy, "marcus-arch", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL boot:") and "scene_message_received_once" in p and "retained artifacts" in p for p in problems), problems


def test_duplicate_recipient_item_is_rejected_by_reconciliation(copy):
    path, document = _persona(copy, "jun-dev")
    rows = document["journal"]["recipient_item_received"]
    document["journal"]["recipient_item_received"] = rows + [dict(next(r for r in rows if "J10-CONSULT" not in r["content"] and r["content"]))]
    _save(copy, "jun-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any("delivery_reconciled" in p and "retained artifacts" in p for p in problems), problems


def test_cited_screen_replaced_with_unrelated_text_is_rejected(copy):
    screen = copy / "screens/lena-po/act4-board-bottom.screen.txt"
    screen.write_text("an unrelated screen\n")
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act4-status:") and "retained artifacts" in p for p in problems), problems


def test_retro_report_with_an_extra_field_is_rejected_from_the_screen_itself(copy):
    screen = copy / "screens/lena-po/res-board-bottom.screen.txt"
    text = screen.read_text()
    assert "or how many." in text
    screen.write_text(text.replace("or how many.", "or how many. 2/3 members contributed"))
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "report_region_has_no_extra_fields" in p for p in problems), problems


def test_a_witness_cannot_weaken_its_own_pinned_predicate_or_kind(copy):
    path, document = _persona(copy, "marcus-arch")
    row = next(x for x in document["beats"]["boot"]["witnesses"] if x["key"] == "scene_message_received_once")
    row["expect"] = {"op": "nonempty"}
    row["value"] = 7
    _save(copy, "marcus-arch", path, document)
    assert any("pinned kind, predicate or derivation" in p for p in J10.check_receipt(copy))
    row["expect"] = {"op": "count", "arg": 1}
    row["value"] = 1
    row["kind"] = "scripted"
    _save(copy, "marcus-arch", path, document)
    assert any("pinned kind, predicate or derivation" in p for p in J10.check_receipt(copy))


def test_duplicated_correlation_endpoint_pair_is_rejected(copy):
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    acks = [c for c in index["correlations"] if c["beat"] == "act1-acks"]
    other = next(c for c in acks if c["a"][1].endswith("nina-ux"))
    jun = next(c for c in acks if c["a"][1].endswith("jun-dev"))
    index["correlations"][index["correlations"].index(other)] = dict(jun)
    index_path.write_text(json.dumps(index, indent=2, ensure_ascii=False) + "\n")
    problems = J10.check_receipt(copy)
    assert any("correlation endpoint pairs differ from the pinned set" in p for p in problems), problems


def test_story_list_with_a_wrong_holder_identity_is_rejected_from_the_event(copy):
    path, document = _persona(copy, "jun-dev")
    event = next(e for e in document["journal"]["recipient_item_received"] if "J10-HOLDERS" in e["content"])
    member = next(x for x in event["stories"]["stories"] if x["holder"]["kind"] == "Member")
    member["holder"]["peer"] = "1220" + "0" * 64
    _save(copy, "jun-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act1-holders:") and "story_list_exact" in p and "retained artifacts" in p for p in problems), problems


def test_decline_reply_event_removed_from_the_journal_is_rejected(copy):
    path, document = _persona(copy, "sami-qa")
    item = next(e["address"]["item"] for e in document["journal"]["recipient_item_received"] if "J10-RETRO" in e["content"])
    rows = document["journal"]["recipient_item_replied"]
    assert any(r["answers"] == item for r in rows)
    document["journal"]["recipient_item_replied"] = [r for r in rows if r["answers"] != item]
    _save(copy, "sami-qa", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "decline_recorded_as_empty_human_decided_retro" in p
               and "retained artifacts" in p for p in problems), problems


def test_ack_row_hiding_extra_text_is_rejected_from_the_screen(copy):
    screen = copy / "screens/lena-po/res-board-bottom.screen.txt"
    text = screen.read_text()
    assert "This report contains" in text
    screen.write_text(text.replace("This report contains", "Time to acknowledge: median 99h \u00b7 400 acknowledgements \u00b7 2/3 members contributed\nThis report contains", 1))
    problems = J10.check_receipt(copy)
    assert any("report_region_has_no_extra_fields" in p for p in problems), problems


def test_auto_send_text_cannot_be_emptied_and_must_name_this_item(copy):
    path, document = _persona(copy, "tom-dev")
    row = next(x for x in document["beats"]["act5-bug"]["witnesses"] if x["key"] == "recipient_sees_auto_sent_mark")
    row["expect"]["arg"] = []
    _save(copy, "tom-dev", path, document)
    assert any("pinned kind, predicate or derivation" in p for p in J10.check_receipt(copy))
    path, document = _persona(copy, "tom-dev")
    row = next(x for x in document["beats"]["act5-bug"]["witnesses"] if x["key"] == "recipient_sees_auto_sent_mark")
    row["expect"]["arg"] = ["[auto-sent]", "Received. Reviewing."]
    _save(copy, "tom-dev", path, document)
    (copy / "screens/tom-dev/act5-tom-auto-sent.screen.txt").write_text("[auto-sent]\nReceived. Reviewing. Open: /team view ri_some_other_item\n")
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act5-bug:") and "auto_sent_mark_names_this_item" in p for p in problems), problems


def test_painted_claim_without_a_designated_screen_is_rejected(copy):
    path, document = _persona(copy, "lena-po")
    row = next(x for x in document["beats"]["act4-status"]["witnesses"] if x["key"] == "report_labels_each_member_source")
    row["screens"] = []
    _save(copy, "lena-po", path, document)
    assert any("act4-status" in p and "pinned kind, predicate or derivation" in p for p in J10.check_receipt(copy))


def _rows(*lines, width=None):
    """A painted quote frame: rows padded to the body width and closed by the right border."""
    width = width or max(len(line) for line in lines)
    return ["\n".join("\u2502\u2502 " + line.ljust(width) + "\u2502" for line in lines)]


def test_preview_with_an_extra_quoted_row_is_not_the_approved_body():
    body = "line one\nline two wraps\nacross rows"
    assert J10.reviewed_matches(_rows("line one", "line two wraps", "across rows"), body)
    assert not J10.reviewed_matches(_rows("Do not approve", "line one", "line two wraps", "across rows"), body)
    assert J10.reviewed_matches(_rows("line one", "line two", width=14) + _rows("line two", "wraps", "across rows", width=14), body)


def test_policy_decision_must_join_the_delivered_task(copy):
    path, document = _persona(copy, "tom-dev")
    for event in document["journal"]["peer_interaction_surfaced"]:
        if event["provenance"]["message_type"] == "design_update":
            event["peer"] = "1220" + "f" * 64
    _save(copy, "tom-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act7-policy:") and "loosening_does_not_defeat_floor" in p and "retained artifacts" in p for p in problems), problems


def test_carried_checkpoints_digest_is_pinned(copy):
    index_path = copy / "index.json"
    index = json.loads(index_path.read_text())
    index["carried_witnesses"]["conflict"]["checkpoints_sha256"] = "0" * 64
    index_path.write_text(json.dumps(index, indent=2) + "\n")
    assert any("act3-carried-conflict" in p and "pinned" in p for p in J10.check_receipt(copy))


def test_verdict_claims_no_unattested_build_revision(copy):
    index = json.loads((copy / "index.json").read_text())
    assert index["binary"]["build_provenance"] == {"attested_revision": None, "verified": False}
    assert not any("built from the recorded revision" in line for line in index["verdict"]["unsupported"])


def test_wrapped_rows_join_with_a_space_but_words_do_not_merge():
    tail = "filler filler filler filler"
    assert J10.reviewed_matches(_rows("payment", "timeout", tail), "payment timeout " + tail)
    assert not J10.reviewed_matches(_rows("payment", "timeout", tail), "paymenttimeout " + tail)
    assert not J10.reviewed_matches(_rows("paymenttimeout", tail), "payment timeout " + tail)
    # A full-width row may split a word at the terminal edge; a short row may not.
    assert J10.reviewed_matches(_rows("aaaaaaaaaa sav", "ed x"), "aaaaaaaaaa saved x")
    assert not J10.reviewed_matches(_rows("aaa sav", "ed x", "bbbbbbbbbbbbbbbbbbbb"), "aaa saved x bbbbbbbbbbbbbbbbbbbb")


def test_decline_reply_carrying_data_is_rejected(copy):
    path, document = _persona(copy, "sami-qa")
    item = next(e["address"]["item"] for e in document["journal"]["recipient_item_received"] if "J10-RETRO" in e["content"])
    for r in document["journal"]["recipient_item_replied"]:
        if r["answers"] == item:
            r["retro"] = {"received": {"story_assignment": 3}}
    _save(copy, "sami-qa", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "decline_recorded_as_empty_human_decided_retro" in p for p in problems), problems


def test_ack_summary_is_recomputed_from_retained_samples(copy):
    path, document = _persona(copy, "jun-dev")
    for r in document["journal"]["recipient_item_replied"]:
        if (r.get("retro") or {}).get("ackTimes"):
            r["retro"]["ackTimes"] = [r["retro"]["ackTimes"][0] + 90]
    _save(copy, "jun-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "aggregate_ack_time_summary_equals_consented" in p for p in problems), problems


def test_ack_row_with_another_unit_is_not_an_acknowledgement_summary():
    parsed = J10.parse_retro_report("Retrospective report · retro_request attempted 1m ago Time to acknowledge: median <1m · 4 contributors "
                                    + J10.RETRO_FOOTER)
    assert parsed["ack"] is None and "contributors" in parsed["leftover"]


def test_item_id_must_equal_the_viewed_argument_not_a_prefix():
    assert J10.viewed_ids("Open: /team view ri_abc123xyz") == ["ri_abc123xyz"]
    assert "ri_abc" not in J10.viewed_ids("Open: /team view ri_abc123xyz")


def test_minimal_member_entry_with_a_state_word_is_rejected(copy):
    screen = copy / "screens/lena-po/act4-board-bottom.screen.txt"
    text = screen.read_text()
    assert "shares minimal)" in text
    screen.write_text(text.replace("shares minimal)", "shares minimal) State: received", 1))
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL act4-status:") and "withheld_state_not_painted_in_minimal_members_entry" in p for p in problems), problems


def test_word_split_across_padded_rows_is_not_a_full_width_wrap():
    # The Act 4 80-column frame: the first row stops short of the right border, so `st`/`ories?` is two words, not one.
    body = "what is your status on your stories?"
    assert not J10.reviewed_matches(_rows("what is your status on your st", "ories?", width=76), body)
    assert J10.reviewed_matches(_rows("what is your status on your st", "ories?", width=30), body)
    full = "J10-CONFLICT-BYTES Nina's design update shows the card before the row is sav"
    assert J10.reviewed_matches(_rows(full, "ed.", width=len(full)), full + "ed.")


def test_retro_aggregate_counts_only_the_reply_that_answers_the_persons_retro_item(copy):
    path, document = _persona(copy, "jun-dev")
    for r in document["journal"]["recipient_item_replied"]:
        if r.get("kind") == {"type": "retro"}:
            r["answers"] = "ri_someOtherItem"
    _save(copy, "jun-dev", path, document)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "aggregate_received_counts_equal_consented" in p for p in problems), problems


def _retro_journals(copy: Path):
    return {a: _persona(copy, a)[1]["journal"] for a in J10.ROSTER}


def _lena_pin(copy: Path) -> str:
    return _persona(copy, "lena-po")[1]["identity"]["peer_pin"]


def test_live_retro_journals_give_a_nonempty_aggregate_through_the_scene_path(copy):
    docs = _retro_journals(copy)
    live = J10.retro_journals(lambda alias, kind: docs[alias].get(kind, []), J10.ROSTER)
    received = J10.retro_expected(live, "received", _lena_pin(copy))
    assert received and received == J10.retro_expected(docs, "received", _lena_pin(copy))
    assert J10.retro_expected(live, "timing", _lena_pin(copy))


def _aggregate_fails(copy):
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "aggregate_received_counts_equal_consented" in p for p in problems), problems


@pytest.mark.parametrize("change", ["missing", "substituted"])
def test_retro_binding_must_name_the_request_senders_peer(copy, change):
    path, document = _persona(copy, "jun-dev")
    rows = document["journal"]
    item = next(e["address"]["item"] for e in rows["recipient_item_received"] if "J10-RETRO" in e["content"])
    events = [e for e in rows["recipient_item_received"] if e["address"].get("item") == item] + \
             [r for r in rows["recipient_item_replied"] if r["answers"] == item]
    for e in events:
        if change == "missing":
            e["address"].pop("boundPeer", None)
        else:
            e["address"]["boundPeer"] = J10.peer_id_of(_persona(copy, "tom-dev")[1]["identity"]["peer_pin"])
    _save(copy, "jun-dev", path, document)
    _aggregate_fails(copy)


def test_misbound_reply_cannot_be_hidden_by_a_board_that_omits_its_share(copy):
    path, document = _persona(copy, "nina-ux")
    item = next(e["address"]["item"] for e in document["journal"]["recipient_item_received"] if "J10-RETRO" in e["content"])
    for r in document["journal"]["recipient_item_replied"]:
        if r["answers"] == item:
            r["address"]["boundPeer"] = J10.peer_id_of(_persona(copy, "tom-dev")[1]["identity"]["peer_pin"])
    _save(copy, "nina-ux", path, document)
    # The board and Lena's recorded witnesses consistently leave Nina's two assignments and one acknowledgement out.
    screen = copy / "screens/lena-po/res-board-bottom.screen.txt"
    text = screen.read_text()
    assert "story_assignment 7" in text and "4 acknowledgements" in text
    screen.write_text(text.replace("story_assignment 7", "story_assignment 5").replace("4 acknowledgements", "3 acknowledgements"))
    lpath, lena = _persona(copy, "lena-po")
    for w in lena["beats"]["res-retro"]["witnesses"]:
        if w["key"] == "aggregate_received_counts_equal_consented":
            w["value"]["story_assignment"] = 5
            w["expect"]["arg"]["story_assignment"] = 5
        if w["key"] == "aggregate_ack_time_summary_equals_consented":
            w["value"][1] = 3
            w["expect"]["arg"][1] = 3
    _save(copy, "lena-po", lpath, lena)
    problems = J10.check_receipt(copy)
    assert any(p.startswith("FAIL res-retro:") and "nina-ux" in p and "missing or misbound" in p for p in problems), problems
    assert not any("the screen shows" in p for p in problems), problems
