"""27.2 slice 3 (unit 3C): the shipped background-task path, launch to follow-up, through the real binary.

Real `RUSTAIN_TUI_BINARY` (debug) in a PTY at 80x24, `rustain ask`, `rustain acp` and a real daemon,
all against one loopback Anthropic-wire endpoint (`fixtures/owned_tasks.py`) that plays the model of
the parent and of every child and records the structure and bytes of each request. Isolated HOME,
operator config and data, no paid API. Every ordering is fixed by a barrier the stub holds (a child's
reply, a parent's reply) or by a structural wait on what the stub or the disk shows; the one
negative observation, "nothing else happens", is a bounded pump of the PTY after the barrier.
Run after the opt-in exists: `[tools.config.background_tasks] enabled = true` in the profile.

Witness table of `story-...-plan.md` (rows T) and the register rows each test settles:

* AC3/8c `test_completed_successor`, `test_park_claim`: a successor recalls the predecessor's
  child-only fact; stale and sibling handles; a parked child claimed by exactly one of two racing
  follow-ups, one charged continuation, the loser told.
* AC4 hosts `test_ask_one_shot_refusal`, `test_acp_prompt_refusal`, `test_daemon_has_no_task`: no
  registration, no child request, no charge; the identically funded interactive control succeeds.
* AC4 `test_admission_and_usage`: no/zero/time-only/forged allowance, oversized `each`/`all`,
  malformed shapes; an over-limit revival denied while a sibling works.
* AC6/7 `test_foreground_barrier`: omitted/false `background` blocks and returns the original
  success, error or cancel; off hides the fields and refuses a forced launch.
* AC8a `test_foreign_output` (also RR-272-4, RR-272-10): another tab's handle, raw spool id and
  alias-shaped id, whole and ranged, `task` follow-up and the file tool; owner controls.
* AC8b `test_session_lifetime` (also RR-272-3): one completion, one charge, one wake across turns;
  closing a tab cancels all its children together and frees capacity; no wake after reopen.
* AC8e `test_lineage_limit`: the third launch of a result-driven chain is refused before it spawns, a
  blocking `task` of the same turn too; a fresh operator delegation works.
* RR-272-2 / R-272b-7 `test_a_cancelled_turn_loses_no_child_and_leaks_no_slot`.
* R-272b-1 is NOT witnessed here: a wake that ends before its first request needs a route that cannot
  prove acceptance (a second, non-Anthropic provider entry), which this fixture does not offer.
* R-272b-2 `test_two_results_close_together_start_two_turns_each_with_its_result`.
* R-272b-5 `test_the_childs_block_is_in_the_transcript_and_in_every_request_of_its_turn`.
* R-272b-6 `test_a_rejected_wake_is_never_resubmitted_as_an_operator_turn`.
Rows settled by the `D` file instead: R-272b-3 (held notice and decision), R-272b-4 is NOT witnessed
here: it needs a plan being executed under a scripted plan card, which no fixture of this suite plays;
the unit test of the plan-outcome guard stays its evidence. R-272b-12 (`start_staged_for`) is the
whole of `test_story_27_2_owned_delivery.py`.

Lane `native_nightly` (tests_tui/lanes.json), not a marker in this file.
"""
import json
import time

import test_story_23_8_trace_capture as base
from fixtures.owned_tasks import (
    goto_tab, kill_only_live_child, switch_model,
    HANDLE_RE, REFUSALS, SENTINEL, SPOOL_RE, WORDS,
    blocking, finished, first_handle, follow_up, handles_seen, leg, park_only_live_child, pump,
    refusal_text, start, task_call, wait_screen, wait_until, wait_wakes,
)
from keys import CTRL_C

FACT = "T272-FACT-A"
SECRET_TAIL = "T272-SECRET-TAIL"


def _no_children(w):
    assert not w.stub.children(), f"a child reached the provider: {w.stub.kinds()}"
    assert not w.child_rows(), f"a child was charged: {w.child_rows()}"


# ── AC3 / 8c ────────────────────────────────────────────────────────────────


def test_completed_successor(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.free.update({"A", "B", "A2", "S"})
        stub.child_text["A"] = f"{SENTINEL}A-DONE the child-only fact is {FACT}"
        stub.child_text["A2"] = f"{SENTINEL}A2-ANSWER built on {FACT}"
        stale = f"owned-h-{'0' * 32}"
        start(tui, stub, "go", [task_call("A")])
        wait_wakes(tui, stub, 1, "A's wake")
        assert first_handle(stub), "the launch returned a live handle, not a final result"
        # A second launch's wake messages A's handle (a linked successor), a stale handle and
        # a sibling's handle, all in one response.
        stub.script["again"] = [task_call("B")]
        stub.wake_script[2] = [lambda s: ("tools", [follow_up(handles_seen(s)[0], "A2"),
                                                    follow_up(stale, "X"),
                                                    follow_up(handles_seen(s)[1], "S")])]
        base._submit(tui, "t272 again")
        wait_until(tui, lambda: stub.children("A2"), "the successor reached the provider")
        successor = stub.children("A2")[0]
        assert FACT in successor["turn_text"] + " ".join(successor["texts"]), \
            "the successor recalls the child-only fact"
        wait_until(tui, lambda: any(f"{SENTINEL}A2-ANSWER" in row["turn_text"] for row in stub.wakes()),
                   "the successor's answer returns as a wake")
        answer = [row for row in stub.wakes() if f"{SENTINEL}A2-ANSWER" in row["turn_text"]][0]
        assert WORDS["owned_child"] in answer["turn_text"], "marked as an owned child's"
        results = stub.results_after("wakecont:2")
        denied = [text for is_error, text in results if is_error and WORDS["denied"] in text]
        assert len(denied) == 1, f"only the stale handle is denied, uniformly: {results}"
        assert stub.children("S"), "a sibling follow-up of the same wake still worked"


def test_park_claim(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.free.update({"A", "W1", "W2"})
        stub.child_text["B"] = f"{SENTINEL}B-ORIGINAL"
        start(tui, stub, "go", [task_call("A", "B", wake="all")])
        wait_until(tui, lambda: stub.live("B").is_set() and stub.done("A").is_set(), "A done, B live")
        finished(tui, stub, "go")
        handles = handles_seen(stub)
        assert len(handles) == 2
        assert "[p] Resume" in park_only_live_child(tui), "B is actually Suspended, not completed"
        # Two follow-ups race for the parked generation, in ONE parent response.
        stub.script["race"] = [("tools", [follow_up(handles[1], "W1", "first message"),
                                          follow_up(handles[1], "W2", "second message")])]
        base._submit(tui, "t272 race")
        finished(tui, stub, "race")
        results = stub.results_after("continuation:race")
        assert len([r for r in results if not r[0]]) == 1 and len([r for r in results if r[0]]) == 1, \
            f"exactly one claim wins, the other is told: {results}"
        winners = [row for tag in ("W1", "W2") for row in stub.children(tag)]
        assert len(winners) == 1, "one same-attempt continuation reached the provider, not two"
        # The original group is superseded: its wake carries A's result and a host fact for B.
        wait_until(tui, lambda: any(f"{SENTINEL}A-DONE" in row["turn_text"] for row in stub.wakes()),
                   "the original group's wake")
        group = [row for row in stub.wakes() if f"{SENTINEL}A-DONE" in row["turn_text"]][0]
        assert WORDS["supervisor"] in group["turn_text"]
        assert f"{SENTINEL}B-ORIGINAL" not in group["turn_text"], "B did not finish as that group's result"


# ── AC4 hosts ───────────────────────────────────────────────────────────────


def _assert_refused_host(w, reason, unregistered=False):
    stub = w.stub
    text = refusal_text(stub, "continuation:")
    if unregistered:
        # `rustain ask` and ACP register no `task` at all: the call is an unknown tool, which is a
        # stronger refusal than the host's own words (those are unreachable there).
        assert "task" not in {n for row in stub.parent_posts() for n in row["tools"]}
        assert reason in text or "Tool not found: task" in text, text
    else:
        assert reason in text, text
    _no_children(w)
    assert len(stub.parent_posts()) == 2, f"only the parent's own two POSTs: {stub.kinds()}"


def _control_succeeds(w):
    """The identically funded interactive session starts the child: the refusal is the host's."""
    stub, tui = w.stub, w.tui()
    stub.script["ctl"] = [task_call("CTL")]
    base._submit(tui, "t272 ctl")
    wait_until(tui, lambda: stub.live("CTL").is_set(), "the control child live")
    assert first_handle(stub, "continuation:ctl")
    stub.release("CTL")


def test_ask_one_shot_refusal(monkeypatch):
    with leg(monkeypatch) as w:
        w.stub.script["ask"] = [task_call("A")]
        done = w.ask("t272 ask", "--yolo")
        assert done.returncode == 0, done.stderr
        _assert_refused_host(w, REFUSALS["ask"], unregistered=True)
        _control_succeeds(w)


def test_acp_prompt_refusal(monkeypatch):
    with leg(monkeypatch) as w:
        w.stub.script["acp"] = [task_call("A")]
        client = w.acp()
        session = client.new_session()
        client.prompt(session, "t272 acp")
        _assert_refused_host(w, REFUSALS["acp"], unregistered=True)
        _control_succeeds(w)


def test_daemon_has_no_task(monkeypatch):
    with leg(monkeypatch) as w:
        stub = w.stub
        stub.script["dmn"] = [task_call("A")]
        w.daemon()
        tui = w.tui(args=["daemon", "attach"], fresh=False)
        base._submit(tui, "t272 dmn")
        # The daemon's model request is the evidence: the schema it was offered has no `task`.
        wait_until(tui, lambda: stub.rows_of("typed:dmn"), "the daemon's model request")
        offered = set(stub.rows_of("typed:dmn")[0]["tools"])
        assert offered and "task" not in offered, f"the daemon's schema offers no task: {sorted(offered)}"
        # Even a model that names the tool anyway starts nothing and spends nothing. The daemon
        # asks permission for ANY tool name before it looks the name up (trunk does the same for an
        # unknown one), and a decision key is inert for 500 ms after the card's first paint, so the
        # answer is repeated until the call was resolved. Its result is "Tool not found".
        wait_screen(tui, lambda s: "[y] Allow" in s, "the unknown tool's card")
        for _ in range(20):
            if stub.rows_of("continuation:dmn"):
                break
            tui.send("y")
            pump(tui, 30)
        wait_until(tui, lambda: stub.rows_of("continuation:dmn"), "the call was resolved")
        assert refusal_text(stub, "continuation:dmn") == "Tool not found: task"
        _no_children(w)
        assert len(stub.parent_posts()) == 2


def test_a_killed_handle_is_not_followed_up_and_says_so(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        start(tui, stub, "go", [task_call("A")])
        wait_until(tui, lambda: stub.live("A").is_set(), "child A live")
        finished(tui, stub, "go")
        kill_only_live_child(tui)
        wait_until(tui, lambda: stub.gone("A").is_set(), "the held child request was closed by the kill")
        wait_wakes(tui, stub, 1, "the cancelled child's wake")
        handle = first_handle(stub)
        stub.script["again"] = [("tools", [follow_up(handle, "A2")])]
        base._submit(tui, "t272 again")
        finished(tui, stub, "again")
        result = stub.results_after("continuation:again")
        assert result and result[0][0], f"the follow-up is an error: {result}"
        assert "was cancelled" in result[0][1] and handle in result[0][1], result
        assert "read_task_output" in result[0][1], "it says how to read what is left"
        pump(tui, 20)
        assert not stub.children("A2"), "nothing was started for a killed handle"


# ── AC4 admission and usage ─────────────────────────────────────────────────


def _refused_launch(monkeypatch, call, why, **options):
    """A launch the product must refuse: zero children, zero charges, the reason in the result."""
    with leg(monkeypatch, **options) as w:
        stub, tui = w.stub, w.tui()
        start(tui, stub, "bad", [call])
        finished(tui, stub, "bad")
        text = refusal_text(stub)
        assert any(is_error for is_error, _ in stub.results_after("continuation:")), (why, text)
        _no_children(w)
        return text


def test_admission_and_usage(monkeypatch):
    limit = "[subagents]\nchild_token_limit = {}\nchild_time_limit_secs = 600\n"
    good = task_call("A")
    # No allowance, time only, zero, and an allowance too small for one request (a forged cap in
    # the call is just input: it must not widen anything).
    for why, subagents in (
        ("none", ""),
        ("time only", "[subagents]\nchild_time_limit_secs = 60\n"),
        ("zero", limit.format(0)),
    ):
        text = _refused_launch(monkeypatch, good, why, subagents=subagents)
        assert REFUSALS["allowance"] in text or WORDS["launch_refused"] in text, (why, text)
    # A forged cap in the call is just input: with an allowance too small for one request the
    # child starts and its first request is refused at admission, never sent.
    forged = task_call("A", extra={"token_limit": 10_000_000, "child_token_limit": 10_000_000})
    with leg(monkeypatch, subagents=limit.format(1000)) as w:
        tui = w.tui()
        start(tui, w.stub, "forged", [forged])
        wait_wakes(tui, w.stub, 1, "the failed child's wake")
        assert "was not sent" in w.stub.wakes()[0]["turn_text"]
        _no_children(w)
    # Shapes: an `all` batch over eight, an `each` batch over the wake limit, malformed members.
    text = _refused_launch(monkeypatch, task_call(*[f"M{n}" for n in range(9)], wake="all"), "all>8")
    assert REFUSALS["batch"] in text or REFUSALS["wake_all"] in text, text
    text = _refused_launch(monkeypatch, task_call(*[f"E{n}" for n in range(6)], wake="each"), "each>5")
    assert REFUSALS["wake_each"] in text and 'wake: "all"' in text, text
    _refused_launch(monkeypatch, ("task", {"background": True, "tasks": []}), "empty")
    _refused_launch(monkeypatch, ("task", {"background": True, "description": "d", "prompt": "p",
                                           "tasks": [{"description": "d", "prompt": "p"}]}), "mixed")
    _refused_launch(monkeypatch, ("task", {"background": True, "wake": "sometimes", "description": "d",
                                           "prompt": "CHILDMARK-Z x"}), "mode")
    # Positive control, then the over-limit revival: A's own reported usage spends its whole
    # allowance, so a follow-up to A is denied; a sibling has its own allowance and works.
    # (A request reserves its 4096-token output maximum plus an input ceiling that counts the
    # child's whole tool schema, so the allowance is sized well above one reservation.)
    with leg(monkeypatch, subagents=limit.format(16000)) as w:
        stub, tui = w.stub, w.tui()
        stub.free.update({"A", "B", "A2"})
        stub.child_usage["A"] = (15900, 50)
        start(tui, stub, "go", [task_call("A")])
        wait_wakes(tui, stub, 1, "A's wake")
        handle = first_handle(stub)
        assert handle and len(stub.children("A")) == 1, "the control launch ran and was charged"
        stub.script["again"] = [("tools", [follow_up(handle, "A2"), task_call("B")])]
        base._submit(tui, "t272 again")
        finished(tui, stub, "again")
        # The spent child is not revived: its next request is refused at reservation and never
        # sent (admission cannot know the request's size), so no provider request is made for it.
        wait_wakes(tui, stub, 2, "the revived child's failure reaches the parent")
        assert not stub.children("A2"), "no provider request for the over-limit revival"
        assert any("was not sent" in row["turn_text"] for row in stub.wakes()), stub.kinds()
        wait_until(tui, lambda: stub.children("B"), "the sibling still works")


# ── AC6 / 7 ─────────────────────────────────────────────────────────────────


def test_foreground_barrier(monkeypatch):
    for enabled in (True, False):
        with leg(monkeypatch, background=enabled) as w:
            stub, tui = w.stub, w.tui()
            schema = None
            for omitted in (True, False):
                label = f"blk{int(omitted)}{int(enabled)}"
                extra = {} if omitted else {"background": False}
                tag = f"K{int(omitted)}{int(enabled)}"
                start(tui, stub, label, [blocking(tag, **extra)])
                wait_until(tui, lambda tag=tag: stub.live(tag).is_set(), f"{label}: the child is live")
                pump(tui)
                assert not stub.rows_of(f"continuation:{label}"), \
                    "the tool result stays outstanding through the barrier"
                stub.release(tag)
                finished(tui, stub, label)
                result = refusal_text(stub, f"continuation:{label}")
                assert f"{SENTINEL}{tag}-DONE" in result and not HANDLE_RE.search(result), \
                    "the original final result, not a handle"
                schema = stub.rows_of(f"typed:{label}")[0]["schema"].get("task") or {}
            fields = set((schema.get("properties") or {}))
            assert ("background" in fields) is enabled, f"background tasks {'on' if enabled else 'off'}: {fields}"
            assert not stub.wakes(), "a blocking call never wakes the parent"
            # The error and the cancel of a blocking call are reported as they always were.
            stub.child_error.add("ERR")
            start(tui, stub, "err", [blocking("ERR")])
            finished(tui, stub, "err")
            assert any(is_error for is_error, _ in stub.results_after("continuation:err"))
            start(tui, stub, "cxl", [blocking("CXL")])
            wait_until(tui, lambda: stub.live("CXL").is_set(), "the child to cancel is live")
            tui.send(CTRL_C)
            wait_until(tui, lambda: stub.gone("CXL").is_set(), "the cancelled child's connection closed")
            if not enabled:
                start(tui, stub, "forced", [task_call("F")])
                finished(tui, stub, "forced")
                assert not stub.children("F"), "a forced background launch starts nothing"
                assert any(is_error for is_error, _ in stub.results_after("continuation:forced"))
            assert not stub.wakes()


# ── AC8a, RR-272-4, RR-272-10 ───────────────────────────────────────────────


def test_foreign_output(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.free.add("A")
        stub.child_text["A"] = json.dumps({"rows": ["x" * 120] * 80, "tail": f"{SENTINEL}A-{SECRET_TAIL}"})
        assert len(stub.child_text["A"]) > 8192
        start(tui, stub, "go", [task_call("A")])
        wait_wakes(tui, stub, 1, "tab 1's wake")
        handle = first_handle(stub)
        wait_until(tui, lambda: w.protected_files(), "the child's protected spool file")
        raw_id = SPOOL_RE.search(w.protected_files()[0].name).group(0)
        path = str(w.protected_files()[0])
        asked = len(stub.parent_posts())
        # Tab 2's agent tries every name and the file itself, whole and ranged.
        tui.new_tab()
        goto_tab(tui, 2)
        probes = []
        for name in (handle, raw_id, f"owned-a-{'0' * 32}"):
            probes.append(("read_task_output", {"task_id": name}))
            probes.append(("read_task_output", {"task_id": name, "range": "0-200"}))
        probes.append(("task", {"task_id": handle, "description": "steal", "prompt": "CHILDMARK-STEAL x"}))
        probes.append(("Read", {"file_path": path}))
        stub.script["steal"] = [("tools", [(n, i) for n, i in probes])]
        base._submit(tui, "t272 steal")
        finished(tui, stub, "steal")
        results = stub.results_after("continuation:steal")
        assert len(results) == len(probes), results
        for is_error, text in results[:-1]:
            assert is_error and (WORDS["denied"] in text or "Invalid" in text), text
        assert results[-1][0] or SECRET_TAIL not in results[-1][1], "the file tool did not return the output"
        for row in stub.rows_of("continuation:steal"):
            assert SECRET_TAIL not in row["turn_text"] + " ".join(row["texts"])
        assert not stub.children("STEAL"), "no foreign follow-up spawned"
        # The owner reads its own output whole and by range; a blocking child is read as before.
        goto_tab(tui, 1)
        stub.script["mine"] = [("tools", [("read_task_output", {"task_id": handle}),
                                          ("read_task_output", {"task_id": handle, "range": "0-60"})])]
        base._submit(tui, "t272 mine")
        finished(tui, stub, "mine")
        whole, ranged = stub.results_after("continuation:mine")
        assert not whole[0] and SECRET_TAIL in whole[1], "the owner reads its whole >8 KiB result"
        assert not ranged[0] and 0 < len(ranged[1]) <= 400 and SECRET_TAIL not in ranged[1]
        assert asked < len(stub.parent_posts())


# ── AC8b, RR-272-3 ──────────────────────────────────────────────────────────


def test_session_lifetime(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        start(tui, stub, "go", [task_call("A")])
        wait_until(tui, lambda: stub.live("A").is_set(), "child A live")
        finished(tui, stub, "go")
        # Across turns: another turn runs while A is still blocked.
        start(tui, stub, "two", [])
        finished(tui, stub, "two")
        assert not stub.wakes(), "no result yet"
        stub.release("A")
        wait_wakes(tui, stub, 1, "A's single wake")
        pump(tui)
        assert len(stub.wakes()) == 1 and len(stub.children("A")) == 1, "one completion, one wake"
        assert len(w.child_rows()) == 1, "charged once"
    # Closing the owning tab while children are blocked cancels them together.
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        tui.new_tab()
        goto_tab(tui, 2)
        tags = ("A", "B", "C")
        start(tui, stub, "go", [task_call(*tags, wake="all")])
        wait_until(tui, lambda: all(stub.live(t).is_set() for t in tags), "three live children")
        finished(tui, stub, "go")
        started = time.monotonic()
        tui.close_tab()
        wait_until(tui, lambda: all(stub.gone(t).is_set() for t in tags),
                   "every child of the closed tab cancelled", timeout=30)
        assert time.monotonic() - started < 30, "cancelled together, not one 30 s drain after another"
        for tag in tags:
            stub.release(tag)
        pump(tui)
        assert not stub.wakes(), "a closed session is never woken"
        # Capacity is free again: a new tab launches a full batch.
        tui.new_tab()
        start(tui, stub, "again", [task_call("D", "E", "F", wake="all")])
        wait_until(tui, lambda: all(stub.live(t).is_set() for t in "DEF"), "the capacity was freed")


# ── AC8e ────────────────────────────────────────────────────────────────────


def test_lineage_limit(monkeypatch):
    with leg(monkeypatch, lineage=2) as w:
        stub, tui = w.stub, w.tui()
        stub.free.update({"A", "B", "C", "D", "E"})
        stub.wake_script[1] = [task_call("B")]
        stub.wake_script[2] = [("tools", [task_call("C"), blocking("D")])]
        start(tui, stub, "go", [task_call("A")])
        wait_wakes(tui, stub, 2, "the second wake of the chain")
        wait_until(tui, lambda: stub.rows_of("wakecont:2"), "the second wake's tool results")
        results = stub.results_after("wakecont:2")
        assert len(results) == 2 and all(is_error for is_error, _ in results), results
        assert all(REFUSALS["lineage"] in text for _, text in results), results
        assert not stub.children("C") and not stub.children("D"), "refused before anything spawned"
        # A fresh operator delegation is a new lineage and works.
        stub.script["fresh"] = [task_call("E")]
        base._submit(tui, "t272 fresh")
        wait_until(tui, lambda: stub.children("E"), "the fresh delegation's child ran")


# ── register rows ───────────────────────────────────────────────────────────


def test_a_cancelled_turn_loses_no_child_and_leaks_no_slot(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.hold_parent("continuation:go")
        start(tui, stub, "go", [task_call("A", "B", wake="all")])
        for tag in ("A", "B"):
            wait_until(tui, lambda tag=tag: stub.live(tag).is_set(), f"child {tag} live")
        wait_until(tui, lambda: stub.parent_held.get("continuation:go") is not None
                   and stub.parent_held["continuation:go"].is_set(), "the turn waits for its continuation")
        tui.send(CTRL_C)
        pump(tui)
        assert not stub.gone("A").is_set() and not stub.gone("B").is_set(), \
            "ending the turn does not cancel the owner's children"
        stub.release("A")
        stub.release("B")
        wait_wakes(tui, stub, 1, "the group's wake after the turn was cancelled")
        text = stub.wakes()[0]["turn_text"]
        assert f"{SENTINEL}A-DONE" in text and f"{SENTINEL}B-DONE" in text, "no member was lost"
        # Slots were not leaked: another full batch still launches.
        start(tui, stub, "more", [task_call("C", "D", "E", "F", wake="all")])
        wait_until(tui, lambda: all(stub.live(t).is_set() for t in "CDEF"), "capacity is intact")


def test_two_results_close_together_start_two_turns_each_with_its_result(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        start(tui, stub, "go", [task_call("A", "B")])
        for tag in ("A", "B"):
            wait_until(tui, lambda tag=tag: stub.live(tag).is_set(), f"child {tag} live")
        finished(tui, stub, "go")
        stub.release("A")
        stub.release("B")
        wait_wakes(tui, stub, 2, "both wakes")
        pump(tui, 40)
        wakes = stub.wakes()
        assert len(wakes) == 2, f"exactly two turns: {stub.kinds()}"
        assert sorted(sentinel for row in wakes for sentinel in row["sentinels"]) == [
            f"{SENTINEL}A-DONE", f"{SENTINEL}B-DONE"], "each turn carries its own result"
        assert all(len(row["sentinels"]) == 1 for row in wakes)


def test_the_childs_block_is_in_the_transcript_and_in_every_request_of_its_turn(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.free.add("A")
        stub.child_text["A"] = f"{SENTINEL}A-DONE visible text T272-VISIBLE"
        stub.wake_script[1] = [("tool", "Read", {"file_path": "t272-missing.txt"})]
        start(tui, stub, "go", [task_call("A")])
        wait_until(tui, lambda: stub.rows_of("wakecont:1"), "the wake turn's second request")
        for kind in ("wake:1", "wakecont:1"):
            row = stub.rows_of(kind)[0]
            assert f"{SENTINEL}A-DONE" in row["turn_text"] and WORDS["owned_child"] in row["turn_text"], \
                f"{kind} carries the child's marked block"
        wait_screen(tui, lambda s: "T272-VISIBLE" in s, "the operator sees what the child wrote")


def test_a_rejected_wake_is_never_resubmitted_as_an_operator_turn(monkeypatch):
    with leg(monkeypatch) as w:
        stub, tui = w.stub, w.tui()
        stub.free.add("A")
        stub.wake_fail = {1}
        start(tui, stub, "go", [task_call("A")])
        wait_wakes(tui, stub, 1, "A's wake request")
        pump(tui, 40)
        order = stub.kinds()
        after = order[order.index("wake:1") + 1:]
        assert not [kind for kind in after if kind.startswith("typed:")], \
            f"a typed turn followed the wake: {after}"
