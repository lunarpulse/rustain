"""21.4 smoke legs A1/A2a/A2b/Ba/Bb1a/Bb2a (one core test, local and attached); debug binary.

No API/new marker, sleeps, imported driving helpers or canonical receipts. A
held loopback model turn crosses a tiny budget over scrolled Help. Unknown local
slash commands / attached-local refusals create notices; a draft guards quit.
Structural waits require the whole box, footer, status and cursor, not a title
substring. Raw sent/received bytes, settled screens, dated logs and binary SHA
stay in an env-scoped scratch run; publication is the parent's responsibility.
Bb2a extends the main node: palette caret/paste in both hosts, local Search and
ReverseSearch. The scratch-path control is filesystem-only: it checks that the
workspace scratch stays socket-bounded and that the evidence override is portable.
The Bb1b-i/ii, Bb2b and C legs and the offline frame-dump mode with its exporters
are retired (tui-5b); the behaviours they guarded are asserted in Rust.
"""
from contextlib import ExitStack
from datetime import datetime, timezone
import codecs
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import runpy
import signal
import socket
import subprocess
import tempfile
import threading
import time
import traceback

import harness
import pexpect
import pytest

KEY = "sk-ant-21-4-loopback-key-canary"
NOTICES = ("a1-first-invalid", "a1-second-invalid", "a1-third-invalid")
DRAFT = "A1-kept-draft"
LOG = "System · Notifications"
QUIT = "System · Notifications › System · Quit"
HELP = "Help — Rustain Keybindings"
HELP_LOG = HELP+" › System · Notifications"
HELP_QUIT = HELP+" › System · Quit"
BUDGET = HELP+" › Decision: Daily budget"
BUDGET_RAIL = ("[y] Continue", "[s] Switch model", "[p] Pause until tomorrow", "[Esc] Later")
NO_DECISIONS = "No decisions waiting"
TURN = "A2b-held-budget"
REPLY = "A2b budget completion"
# Markdown hard breaks keep sixty real rows at every width; the inherited A2b
# completion marker remains last and fits in its bottom-of-Stage predicate.
SEARCH_REPLY = "".join(f"Bb1a-row-{row:02}  \n" for row in range(60))+REPLY
DEFAULT_EVIDENCE = Path(tempfile.gettempdir()) / "rustain-21-4-smoke"
SCRATCH = Path(tempfile.gettempdir())
# A long TMPDIR is fine for evidence, but not for an AF_UNIX workspace socket.
if len(os.fsencode(SCRATCH / "r214-12345678/a/data/daemons" / ("0"*16+".sock"))) >= 108:
    SCRATCH = Path("/tmp")


def _evidence_parent():
    """Keep the explicit publication override independent of workspace sockets."""
    return Path(os.environ.get("RUSTAIN_CAPTURE_EVIDENCE_DIR", DEFAULT_EVIDENCE)).resolve()


def _smoke_paths():
    """Select workspace scratch and publication parent without starting a smoke."""
    return SCRATCH, _evidence_parent()


def _box(screen, title, rail, closing=None):
    """Require the exact A8 sheet/centered rectangle, including every border."""
    rows = screen.split("\n")
    if len(rows) not in (16, 24, 30) or any(len(row) != len(rows[0]) for row in rows):
        return None
    width, region_height = len(rows[0]), len(rows)-4-_strip_rows(screen)
    if width < 60:
        return None
    box_width, box_height = ((width, region_height) if width < 100 else
                            (width*9//10, min(region_height, max(5, region_height*85//100))))
    left, top = (width-box_width)//2, (region_height-box_height)//2
    box = [row[left:left+box_width] for row in rows[top:top+box_height]]
    if not (box[0].startswith("┌ "+title+" ") and box[0].endswith("┐")):
        return None
    if not (box[-1].startswith("└") and box[-1].endswith("┘")):
        return None
    if closing is not None and closing not in box[-1]:
        return None
    if closing is None and box[-1] != "└"+"─"*(box_width-2)+"┘":
        return None
    if any(not (row.startswith("│") and row.endswith("│")) for row in box[1:-1]):
        return None
    body = tuple(box[1:-1])
    content = [row[1:-1].strip() for row in body if row[1:-1].strip()]
    return body if not rail or (content and rail in content[-1]) else None


def _status(screen, state="Ready"):
    rows = screen.split("\n")
    return (len(rows) in (16, 24, 30) and harness.composer_top(rows) == len(rows)-3
            and state in rows[-4] and rows[-1].startswith("└") and rows[-1].endswith("┘"))


def _composer(screen, state="Ready"):
    rows = screen.split("\n")
    return (rows[-2][1:-1].strip() if _status(screen, state)
            and rows[-2].startswith("│") and rows[-2].endswith("│") else None)


def _bb1a_shell(screen, draft):
    """Complete shell, including a full eight-line composer, not a title hit."""
    rows = screen.split("\n")
    if (len(rows) not in (16, 24, 30) or len(rows[0]) not in (60, 80, 130)
            or any(len(row) != len(rows[0]) for row in rows)):
        return None
    top = harness.composer_top(rows)
    if (top is None or top < 2 or not rows[top].endswith("┐")
            or not re.search(r"\bReady\b", rows[top-1])
            or rows[-1] != "└"+"─"*(len(rows[0])-2)+"┘"
            or any(not (r.startswith("│") and r.endswith("│")) for r in rows[top+1:-1])
            or [r[1:-1].strip() for r in rows[top+1:-1]] != ([line.strip() for line in draft.split("\n")] if draft else [""])):
        return None
    return rows, top-1-_strip_rows(screen)


def _strip_rows(screen):
    """Story 21.7: 1 when the mission strip row sits above the status row (the Stage region
    every frame and menu is laid out in ends above it), 0 when it yielded to the Stage."""
    return 1 if harness.strip_row(screen) else 0


def _bb1a_search(screen, query, count, hidden, draft=""):
    shell = _bb1a_shell(screen, draft)
    if not shell or not hidden:
        return None
    rows, status = shell
    prefix = "Search: "+query
    expected = prefix+" "*(len(rows[0])-len(prefix)-len(count))+count
    owners = [y for y, row in enumerate(rows[:status]) if row.startswith("Search: ")]
    return tuple(rows[:status]) if owners == [0] and rows[0] == expected else None


def _bb1a_match(screen, hidden, draft=""):
    stage = _bb1a_search(screen, "A2b", "2/2", hidden, draft)
    # Row zero can share the overpainted Stage-top line when no metadata leads it.
    return stage if stage and "Bb1a-row-01" in "\n".join(stage[1:]) and REPLY not in screen else None


def _bb1a_base(screen, draft):
    shell = _bb1a_shell(screen, draft)
    if not shell or any(token in screen for token in ("Search: ", "┌ Reverse Search ")):
        return None
    return tuple(shell[0][:shell[1]])


def _bb1a_reverse(screen, query, selected, caret_cells, hidden, draft=DRAFT, position=None):
    shell = _bb1a_shell(screen, draft)
    if not shell or not hidden:
        return None
    rows, status = shell
    box = _bottom_box(screen, "Reverse Search", len(rows[0]), status)
    # strip() removes the query prefix's trailing space in the unfiltered state.
    if not box or box[1][1:-1].strip() != ("(reverse-search): "+query).rstrip():
        return None
    top = status-len(box)
    position = len(query) if position is None else position
    if {(x, y) for x, y in caret_cells if y == top+1} != {(19+position, top+1)}:
        return None
    selected_rows = [row[1:-1].strip() for row in box[2:-1] if "▸ " in row]
    if selected is None:
        return box if not selected_rows else None
    # Prefix and closing quote survive ellipsis; never require a long entry tail.
    return box if (len(selected_rows) == 1 and selected_rows[0].startswith('▸ "'+selected)
                   and selected_rows[0].endswith('"')) else None


def _reversed_cells(tui):
    return [(x, y) for y in range(tui.screen.lines) for x in range(tui.screen.columns)
            if tui.screen.buffer[y][x].reverse]


def _help_box(screen):
    return _box(screen, HELP, "", closing="j/k scroll  ? close")


def _help_scrolled(screen):
    """The third scroll's final body row must arrive; the border is unchanged."""
    body = _help_box(screen)
    if body is None:
        return False
    first, last = body[0][1:-1].strip(), body[-1][1:-1].strip()
    width = len(screen.split("\n", 1)[0])
    if width == 80:
        # 21.7: the mission strip row shortens the Stage by one, so the final row is the previous one.
        return first == "close." and last.startswith("Shift+Wheel   Scroll half page per tick")
    return False


def _model_box(screen, title="Select Model"):
    body = _box(screen, title, "Esc close")
    return body if body and any(row[1:-1].strip().startswith("▸ ") for row in body) else None


def _palette_unfiltered(screen):
    body = _box(screen, HELP+" › Command Palette", "Up/Down move  Enter run  Esc close", closing="1/")
    count = re.search(r"(?m)^ *└ 1/([1-9]\d*) ─+┘ *$", screen)
    return body if (body and count and body[0][1:-1].strip() == ">"
                    and 3 < sum(bool(row[1:-1].strip()) for row in body) <= int(count[1])+2) else None


def _palette_models(screen):
    body = _box(screen, HELP+" › Command Palette", "")
    if not body:
        return None
    content = [row[1:-1].strip() for row in body if row[1:-1].strip()]
    return body if (len(content) == 3 and content[0] == "> /models"
                    and content[1].split()[0] == "/models"
                    and all(key in content[-1] for key in ("Enter", "run", "Esc", "close"))) else None


def _bottom_box(screen, title, width, bottom, closing=None):
    """Exact centered, bottom-anchored rectangle; never accept a partial border."""
    rows = screen.split("\n")
    if len(rows) not in (16, 24, 30) or any(len(row) != len(rows[0]) for row in rows):
        return None
    left = (len(rows[0])-width)//2
    tops = [y for y in range(bottom-2)
            if rows[y][left:left+width].startswith("┌ "+title+" ")]
    if len(tops) != 1:
        return None
    box = tuple(row[left:left+width] for row in rows[tops[0]:bottom])
    prefix = "┌ "+title+" "
    if box[0] != prefix+"─"*(width-len(prefix)-1)+"┐":
        return None
    if closing is None:
        if box[-1] != "└"+"─"*(width-2)+"┘":
            return None
    elif not (box[-1].startswith("└") and box[-1].endswith("┘") and closing in box[-1]):
        return None
    if any(not (row.startswith("│") and row.endswith("│")) for row in box[1:-1]):
        return None
    return box


def _cue(screen):
    match = re.search(r"Needs you \((\d+)\) \^X q", screen.split("\n")[-4])
    return int(match[1]) if match else None


def _budget_box(screen):
    """The budget decision is an ordinary L3 frame over Help (Story 21.6): the exact
    A8 sheet/centered rectangle, never the old bottom-anchored box."""
    box = _box(screen, BUDGET, "[Esc] Later")
    if not box:
        return None
    content = [row[1:-1].strip() for row in box if row[1:-1].strip()]
    text = " ".join(content)
    return box if ("Daily budget ($0.00) reached." in text
                   and all(pair in text for pair in BUDGET_RAIL)) else None


def _popup_box(screen):
    rows = screen.split("\n")
    box = _bottom_box(screen, "Commands", len(rows[0]), len(rows)-4)
    return box if box and len(box) == 3 and box[-2][1:-1].strip().startswith("/detach  ") else None


def _leader_box(screen, feedback=None):
    rows = screen.split("\n")
    box = _bottom_box(screen, "Ctrl+X", len(rows[0]), len(rows)-4-_strip_rows(screen), feedback)
    return box if box and "[Esc] Cancel" in box[-2] else None


def _no_decisions_menu(screen):
    return _leader_box(screen, NO_DECISIONS)


def _notice_ready(screen, command, attached=False):
    """Unique surviving toast prefix plus an empty, fully settled composer."""
    rows = screen.split("\n")
    top = harness.composer_top(rows)
    if (top != len(rows)-3 or not rows[top].endswith("┐")
            or not rows[-1].startswith("└") or not rows[-1].endswith("┘")
            or rows[top+1] != "│"+" "*(len(rows[top+1])-2)+"│"
            or not re.search(r"│ Ready(?:[ │]|$)", rows[top-1])):
        return False
    text = (f"Info {command} is not available" if attached
            else f"Warning Unknown command: {command}")
    prefix = re.compile(rf"^{re.escape(text)}(?:\s|…|│|$)")
    return any(prefix.match(cell.lstrip()) for row in harness.toast_rows(screen, rows=3)
               for cell in row.split("│"))


def _selected(tui, notices=NOTICES):
    """Selection is the actual reverse-video record, never a matching toast."""
    for y, row in enumerate(tui.screen.display[:20]):
        for marker in notices:
            x = row.find(marker)
            if x >= 0 and any(tui.screen.buffer[y][c].reverse for c in range(x, x+len(marker))):
                return marker
    return None


class _Terminal:
    def __init__(self, stack, binary, args, ws, env, evidence, tag, errors):
        self.tag, self.evidence, self.errors = tag, evidence, errors
        self.screen = harness.TerminalScreen(80, 24)
        self.stream = harness.pyte.Stream(self.screen)
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.sent = []
        self.frames = stack.enter_context((evidence / f"{tag}.screens.jsonl").open("w"))
        raw = stack.enter_context((evidence / f"{tag}.terminal.bin").open("wb"))
        self.child = pexpect.spawn(str(binary), args=args, cwd=str(ws), env=env,
                                   encoding=None, dimensions=(24, 80), timeout=60)
        self.child.logfile_read = raw
        self.child.delayafterclose = self.child.delayafterterminate = 0
        stack.callback(self.stop)

    def read(self, timeout=0.2):
        try:
            data = self.child.read_nonblocking(65536, timeout=timeout)
        except pexpect.TIMEOUT:
            assert self.child.isalive(), f"{self.tag} exited unexpectedly"
            return
        self.stream.feed(self.decoder.decode(data))
        self.frames.write(json.dumps({"at": time.monotonic(), "screen": "\n".join(self.screen.display),
                                     "cursor_hidden": self.screen.cursor.hidden})+"\n")
        self.frames.flush()

    def wait(self, predicate, label, timeout=60):
        deadline = time.monotonic()+timeout
        # At least one PTY read after every input prevents accepting a stale screen.
        while time.monotonic() < deadline:
            if not self.errors.empty():
                raise AssertionError(self.errors.get_nowait())
            self.read(min(0.2, max(0, deadline-time.monotonic())))
            screen = "\n".join(self.screen.display)
            if predicate(screen):
                return screen
        raise AssertionError(f"{self.tag}: timed out: {label}\n"+"\n".join(self.screen.display))

    def settle(self, predicate, seconds, label):
        """Observe bounded structural snapshots beyond a guard, never sleep/replay."""
        self.wait(predicate, label)
        after = time.monotonic()+seconds
        return self.wait(lambda s: predicate(s) and time.monotonic() >= after, label, timeout=seconds+5)

    def send(self, label, data):
        self.sent.append({"label": label, "hex": data.hex()})
        (self.evidence / f"{self.tag}.sent.json").write_text(json.dumps(self.sent, indent=2)+"\n")
        assert os.write(self.child.child_fd, data) == len(data)

    def capture(self, label, screen):
        (self.evidence / f"{self.tag}-{label}.screen.txt").write_text(screen+"\n")
        (self.evidence / f"{self.tag}-{label}.frame.json").write_text(json.dumps({
            "screen": screen, "cursor_hidden": self.screen.cursor.hidden,
            "cursor": [self.screen.cursor.x, self.screen.cursor.y],
            "reversed_cells": _reversed_cells(self)}, sort_keys=True)+"\n")

    def exit(self):
        self.send("guarded final quit", b"\x11")
        self.wait(lambda s: _box(s, "System · Quit", "Stay") and _status(s),
                  "settled final quit question and complete keys")
        self.send("confirm final quit", b"y")
        deadline = time.monotonic()+30
        while time.monotonic() < deadline:
            try:
                self.read()
            except pexpect.EOF:
                self.child.close()
                assert (self.child.exitstatus, self.child.signalstatus) == (0, None)
                return
        raise AssertionError(f"{self.tag}: explicit quit did not exit")

    def stop(self):
        # Only the child/group we own; no shell pkill and no key-based teardown.
        if self.child.isalive():
            group = os.getpgid(self.child.pid)
            kill = lambda sig: os.killpg(group, sig) if group == self.child.pid else os.kill(self.child.pid, sig)
            kill(signal.SIGTERM)
            try:
                self.child.expect(pexpect.EOF, timeout=5)
            except pexpect.TIMEOUT:
                kill(signal.SIGKILL)
                self.child.expect(pexpect.EOF, timeout=5)
        self.child.close()


def _daemon(stack, binary, ws, env, evidence):
    log = stack.enter_context((evidence / "daemon.stdout.txt").open("w"))
    proc = subprocess.Popen([str(binary), "daemon", "start", "--foreground"], cwd=ws, env=env,
                            stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    def stop():
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
        proc.wait(timeout=5)
    stack.callback(stop)
    deadline = time.monotonic()+30
    while time.monotonic() < deadline:
        assert proc.poll() is None, (evidence / "daemon.stdout.txt").read_text()
        for path in (Path(env["RUSTAIN_DATA_DIR"]) / "daemons").glob("*.sock"):
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
                probe.settimeout(min(0.2, max(0.001, deadline-time.monotonic())))
                try:
                    probe.connect(str(path))
                    if probe.recv(1):
                        return
                except (FileNotFoundError, ConnectionRefusedError, socket.timeout):
                    pass
    raise AssertionError("daemon did not send its socket challenge")


def _leg(tui, held, release):
    attached = tui.tag == "attached"
    notices = ("mode", "plan", "config") if attached else NOTICES
    tui.wait(lambda s: _status(s) and not tui.screen.cursor.hidden, "Input ready")
    for marker in notices:
        command = "/"+marker
        tui.send("type notice-producing slash plus delimiter", (command+" ").encode())
        tui.wait(lambda s: _composer(s) == command and tui.screen.cursor.x == len(command)+2,
                 "slash delimiter consumed; autocomplete closed")
        tui.send("submit notice-producing slash", b"\r")
        tui.wait(lambda s: _notice_ready(s, command, attached), "settled real notice prefix")
    tui.send("retained draft", DRAFT.encode())
    tui.wait(lambda s: _composer(s) == DRAFT, "draft retained")
    tui.send("Ctrl+X n", b"\x18n")
    screen = tui.wait(lambda s: _box(s, LOG, "[Esc] Close") and _status(s)
                      and all(marker in s for marker in notices) and _selected(tui, notices) == notices[2]
                      and tui.screen.cursor.hidden, "three real notices; newest selected")
    tui.capture("01-log-list", screen)
    tui.send("select non-newest", b"j")
    tui.wait(lambda s: _box(s, LOG, "[Esc] Close") and _selected(tui, notices) == notices[1], "second-newest selected")
    tui.send("open selected detail", b"\r")
    screen = tui.wait(lambda s: _box(s, LOG, "[Esc] Close") and re.search(r"Notifications \((?:[3-9]|\d{2,})\) · detail", s)
                      and notices[1] in s and notices[2] not in s and "[Enter] List" in s
                      and _status(s) and tui.screen.cursor.hidden, "non-newest detail complete")
    before = _box(screen, LOG, "[Esc] Close")
    status_prefix = screen.split("\n")[20].split("Ready", 1)[0]+"Ready"
    tui.capture("02-selected-detail", screen)
    tui.send("Ctrl+Q over log", b"\x11")
    screen = tui.wait(lambda s: _box(s, QUIT, "[n/Esc/Enter] Stay") and _status(s)
                      and s.split("\n")[20].startswith(status_prefix) and tui.screen.cursor.hidden,
                      "Log › Quit breadcrumb; intact status")
    tui.capture("03-log-quit", screen)
    tui.send("cancel quit only", b"n")
    screen = tui.wait(lambda s: _box(s, LOG, "[Esc] Close") == before and QUIT not in s
                      and _status(s) and s.split("\n")[20].startswith(status_prefix)
                      and tui.screen.cursor.hidden, "exact same non-newest detail restored")
    tui.capture("04-exact-detail-restored", screen)
    tui.send("Esc closes log", b"\x1b")
    screen = tui.wait(lambda s: LOG not in s and _status(s) and _composer(s) == DRAFT
                      and not tui.screen.cursor.hidden, "composer cursor visible; draft intact")
    tui.capture("05-composer-restored", screen)
    _help_leg(tui)
    _a2b_leg(tui, held, release)
    if not attached:
        _ba_leg(tui)
        _bb1a_leg(tui)
    _bb2a_leg(tui)
    tui.exit()


def _help_leg(tui):
    tui.send("Ctrl+X ? opens Help", b"\x18?")
    initial = tui.wait(lambda s: _help_box(s) and _status(s) and tui.screen.cursor.hidden,
                       "complete Help with footer and intact status")
    tui.send("scroll Help three rows", b"jjj")
    screen = tui.wait(lambda s: _help_scrolled(s) and _status(s) and tui.screen.cursor.hidden,
                      "third Help scroll's final row settled")
    before = _help_box(screen)
    tui.capture("06-help-scrolled", screen)
    tui.send("Ctrl+X n from Help", b"\x18n")
    screen = tui.wait(lambda s: _box(s, HELP_LOG, "[Esc] Close") and _status(s)
                      and tui.screen.cursor.hidden, "Help › Log breadcrumb and rail")
    tui.capture("07-help-log", screen)
    tui.send("Esc restores Help", b"\x1b")
    screen = tui.wait(lambda s: _help_box(s) == before and _status(s)
                      and tui.screen.cursor.hidden, "exact scrolled Help restored from Log")
    tui.capture("08-exact-help-from-log", screen)
    tui.send("Ctrl+Q over Help", b"\x11")
    screen = tui.wait(lambda s: _box(s, HELP_QUIT, "[n/Esc/Enter] Stay") and _status(s)
                      and tui.screen.cursor.hidden, "Help › Quit breadcrumb and intact status")
    tui.capture("09-help-quit", screen)
    tui.send("cancel Quit over Help", b"n")
    screen = tui.wait(lambda s: _help_box(s) == before and _status(s)
                      and tui.screen.cursor.hidden, "exact scrolled Help restored from Quit")
    tui.capture("10-exact-help-from-quit", screen)
    tui.send("Esc closes Help", b"\x1b")
    screen = tui.wait(lambda s: HELP not in s and _status(s) and _composer(s) == DRAFT
                      and not tui.screen.cursor.hidden, "Help returns to draft and composer cursor")
    tui.capture("11-help-composer-restored", screen)


def _a2b_leg(tui, held, release):
    # A1/A2a retained the draft. Empty it only for the REAL model submission /
    # slash trigger; final restoration checks the same draft again before quit.
    tui.send("clear retained draft for A2b", b"\x7f"*len(DRAFT))
    tui.wait(lambda s: _composer(s) == "" and not tui.screen.cursor.hidden, "empty A2b composer")
    if tui.tag == "local":
        tui.send("real budget model turn", TURN.encode()+b"\r")
        tui.wait(lambda s: held.is_set() and _composer(s, "Streaming...") == "",
                 "real model request reached loopback and remains held")
    else:
        tui.send("attached routed slash filter", b"/det")
        screen = tui.wait(lambda s: _popup_box(s) and _composer(s) == "/det"
                          and not tui.screen.cursor.hidden, "complete attached slash popup")
        tui.capture("12-attached-popup", screen)
        tui.send("rollback provisional slash edit", b"\x1b")
        screen = tui.wait(lambda s: "┌ Commands " not in s and _composer(s) == ""
                          and not tui.screen.cursor.hidden, "exact slash rollback without leaving Input")
        tui.capture("13-attached-popup-rollback", screen)
    busy = "Streaming..." if tui.tag == "local" else "Ready"
    tui.send("A2b Help over held turn or attached composer", b"\x18?")
    tui.wait(lambda s: _help_box(s) and _status(s, busy) and tui.screen.cursor.hidden,
             "complete A2b Help")
    tui.send("A2b third Help scroll", b"jjj")
    screen = tui.wait(lambda s: _help_scrolled(s) and _status(s, busy) and tui.screen.cursor.hidden,
                      "A2b third scroll's exact final row")
    before = _help_box(screen)
    tui.capture("14-a2b-help-before", screen)
    if tui.tag == "local":
        # Last printable was j. Structural PTY reads pass the >1s arrival grace
        # with the provider blocked: arrival must PREEMPT without an explicit q.
        tui.settle(lambda s: held.is_set() and not release.is_set()
                   and _help_box(s) == before and _status(s, busy)
                   and tui.screen.cursor.hidden, 1.1, "held Help beyond printable grace")
        release.set()
        screen = tui.wait(lambda s: _budget_box(s) and _status(s) and _cue(s) == 1
                          and _composer(s) == "" and tui.screen.cursor.hidden,
                          "automatic budget preempts Help with breadcrumb, full rail and Ready cue")
        tui.capture("15-budget-preempts-help", screen)
        tui.settle(lambda s: _budget_box(s) and _status(s) and _cue(s) == 1
                   and tui.screen.cursor.hidden, 0.5, "painted budget beyond 500ms inert guard")
        tui.send("Esc defers only budget", b"\x1b")
        screen = tui.wait(lambda s: _help_box(s) == before and _status(s) and _cue(s) == 1
                          and BUDGET not in s and tui.screen.cursor.hidden,
                          "defer restores exact Help frame body scroll and keeps cue")
        tui.capture("16-help-budget-deferred", screen)
        tui.send("frame-origin Ctrl+X q reopens decision", b"\x18q")
        screen = tui.wait(lambda s: (box := _box(s, HELP+" › Needs you", "[Up/Down] Select"))
                          and any("▸ Daily budget ·" in row for row in box)
                          and any("[Enter] Open" in row and "[Esc] Back" in row for row in box)
                          and _status(s) and _cue(s) == 1 and tui.screen.cursor.hidden,
                          "frame-origin q opens the selected budget in the Needs-you list")
        tui.settle(lambda s: (box := _box(s, HELP+" › Needs you", "[Up/Down] Select"))
                   and any("▸ Daily budget ·" in row for row in box)
                   and _status(s) and _cue(s) == 1 and tui.screen.cursor.hidden,
                   0.6, "Needs-you list beyond its inert guard")
        tui.send("open selected budget", b"\r")
        screen = tui.wait(lambda s: _budget_box(s) and _status(s) and _cue(s) == 1
                          and tui.screen.cursor.hidden, "Enter opens the deferred budget")
        tui.capture("17-budget-reopened", screen)
        tui.settle(lambda s: _budget_box(s) and _status(s) and _cue(s) == 1
                   and tui.screen.cursor.hidden, 0.5, "reopened budget beyond its own 500ms guard")
        tui.send("resolve budget Continue once", b"y")
        screen = tui.wait(lambda s: _help_box(s) == before and _status(s) and _cue(s) is None
                          and BUDGET not in s and tui.screen.cursor.hidden,
                          "resolve restores exact Help and removes decision cue")
        tui.capture("18-help-budget-resolved", screen)
    else:
        tui.send("attached frame-origin leader", b"\x18")
        tui.wait(lambda s: _leader_box(s) and _status(s)
                 and tui.screen.cursor.hidden, "settled frame-origin leader over Help")
        tui.send("attached q is truthful local refusal", b"q")
        screen = tui.wait(lambda s: _no_decisions_menu(s) and _status(s) and _cue(s) is None
                          and BUDGET not in s and tui.screen.cursor.hidden,
                          "truthful No decisions waiting in frame-origin menu; no pane")
        tui.capture("15-attached-no-decisions", screen)
        tui.send("cancel attached leader only", b"\x1b")
        screen = tui.wait(lambda s: _help_box(s) == before and _status(s)
                          and "┌ Ctrl+X " not in s and _cue(s) is None
                          and tui.screen.cursor.hidden, "attached leader returns exact Help")
        tui.capture("16-attached-exact-help", screen)
    tui.send("close A2b Help", b"\x1b")
    tui.wait(lambda s: HELP not in s and _composer(s) == ""
             and not tui.screen.cursor.hidden and (tui.tag != "local" or REPLY in s),
             "A2b Help closed to empty Input and completed real reply")
    tui.send("restore final retained draft", DRAFT.encode())
    screen = tui.wait(lambda s: _composer(s) == DRAFT and _cue(s) is None
                      and not tui.screen.cursor.hidden, "final retained draft and no decisions")
    tui.capture("19-a2b-final-draft", screen)


def _ba_leg(tui):
    tui.send("Ba direct model opener", b"\x18m")
    screen = tui.wait(lambda s: _model_box(s) and _status(s) and _composer(s) == DRAFT
                      and tui.screen.cursor.hidden, "Ba complete Standard model sheet")
    tui.capture("20-ba-model-sheet", screen)
    tui.send("Ba direct model back", b"\x1b")
    tui.wait(lambda s: "Select Model" not in s and _composer(s) == DRAFT
             and not tui.screen.cursor.hidden, "Ba direct opener restores base")
    tui.send("Ba caller Help", b"\x18?")
    tui.wait(lambda s: _help_box(s) and _status(s) and tui.screen.cursor.hidden, "Ba Help caller ready")
    tui.send("Ba caller scroll", b"jjj")
    screen = tui.wait(lambda s: _help_scrolled(s) and _status(s), "Ba exact scrolled Help caller")
    caller = _help_box(screen)
    tui.capture("21-ba-help-caller", screen)
    tui.send("Ba nested palette", b"\x10")
    tui.wait(lambda s: _palette_unfiltered(s) and _status(s)
             and tui.screen.cursor.hidden, "Ba palette above Help")
    tui.send("Ba unique models palette entry", b"/models")
    screen = tui.wait(lambda s: _palette_models(s) and _status(s)
                      and tui.screen.cursor.hidden, "Ba settled unique models entry")
    tui.capture("22-ba-models-entry", screen)
    tui.send("Ba palette action handoff", b"\r")
    screen = tui.wait(lambda s: _model_box(s, HELP+" › Select Model") and _status(s)
                      and "Command Palette" not in s and _composer(s) == DRAFT
                      and tui.screen.cursor.hidden, "Ba handoff closes palette, retains Help caller")
    tui.capture("23-ba-model-handoff", screen)
    tui.send("Ba model returns to palettes caller", b"\x1b")
    screen = tui.wait(lambda s: _help_box(s) == caller and "Select Model" not in s
                      and "Command Palette" not in s and _status(s)
                      and tui.screen.cursor.hidden, "Ba exact Help caller restored, not palette")
    tui.capture("24-ba-exact-caller", screen)
    tui.send("Ba close restored caller", b"\x1b")
    screen = tui.wait(lambda s: HELP not in s and _composer(s) == DRAFT
                      and not tui.screen.cursor.hidden, "Ba caller returns to unchanged draft")
    tui.capture("25-ba-final-draft", screen)


def _bb1a_leg(tui):
    """Local Search Back/Keep and routed history; attached availability unchanged."""
    tui.send("Bb1a clear retained draft for Search", b"\x7f"*len(DRAFT))
    before = tui.wait(lambda s: _bb1a_base(s, "") and REPLY in s
                      and not tui.screen.cursor.hidden, "Bb1a bottom rows and empty Input")
    before_stage = _bb1a_base(before, "")
    tui.capture("26-bb1a-before-search", before)
    for keep in (False, True):
        tui.send("Bb1a real Ctrl+F", b"\x06")
        tui.wait(lambda s: _bb1a_search(s, "", "0/0", tui.screen.cursor.hidden),
                 "Bb1a complete unfiltered Search owner")
        tui.send("Bb1a query matches user and long assistant", b"A2b")
        tui.wait(lambda s: _bb1a_search(s, "A2b", "1/2", tui.screen.cursor.hidden),
                 "Bb1a filtered two-message counter")
        tui.send("Bb1a commit Typing to Navigating", b"\r")
        tui.wait(lambda s: _bb1a_search(s, "A2b", "1/2", tui.screen.cursor.hidden),
                 "Bb1a Navigating first match")
        tui.send("Bb1a navigate to assistant start, not bottom", b"n")
        navigated = tui.wait(lambda s: _bb1a_match(s, tui.screen.cursor.hidden),
                             "Bb1a 2/2 long assistant start and absent bottom marker")
        matched = _bb1a_match(navigated, tui.screen.cursor.hidden)
        assert matched[1:] != before_stage[1:], "navigation must actually change Stage rows"
        tui.capture("29-bb1a-keep-match" if keep else "27-bb1a-back-match", navigated)
        tui.send("Bb1a Navigating Enter keeps" if keep else "Bb1a Esc restores", b"\r" if keep else b"\x1b")
        if keep:
            screen = tui.wait(lambda s: _bb1a_base(s, "") and not tui.screen.cursor.hidden
                              and _bb1a_base(s, "")[1:] == matched[1:]
                              and _bb1a_base(s, "") != before_stage,
                              "Bb1a Enter closes owner and keeps exact observable match rows")
        else:
            screen = tui.wait(lambda s: _bb1a_base(s, "") == before_stage
                              and not tui.screen.cursor.hidden, "Bb1a Esc exact pre-search rows")
        tui.capture("30-bb1a-enter-kept" if keep else "28-bb1a-esc-restored", screen)
    tui.send("Bb1a restore original retained draft", DRAFT.encode())
    tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden, "Bb1a draft restored")
    carets = lambda: _reversed_cells(tui)
    tui.send("Bb1a routed Ctrl+R", b"\x12")
    screen = tui.wait(lambda s: _bb1a_reverse(s, "", None, carets(), tui.screen.cursor.hidden),
                      "Bb1a complete Input popup, unchanged composer, query cursor")
    tui.capture("31-bb1a-reverse-open", screen)
    tui.send("Bb1a history filter", b"a1-")
    screen = tui.wait(lambda s: _bb1a_reverse(s, "a1-", "/a1-third-invalid", carets(), tui.screen.cursor.hidden),
                      "Bb1a filtered newest history selected")
    tui.capture("32-bb1a-reverse-filtered", screen)
    tui.send("Bb1a cycle real history selection", b"\x12")
    screen = tui.wait(lambda s: _bb1a_reverse(s, "a1-", "/a1-second-invalid", carets(), tui.screen.cursor.hidden),
                      "Bb1a older history selection settled")
    tui.capture("33-bb1a-reverse-cycled", screen)
    tui.send("Bb1a accept selected history into composer only", b"\r")
    screen = tui.wait(lambda s: _bb1a_base(s, "/a1-second-invalid") and not tui.screen.cursor.hidden
                      and tui.screen.cursor.x == len("/a1-second-invalid")+2,
                      "Bb1a selected history accepted, popup closed, composer caret")
    tui.capture("34-bb1a-reverse-accepted", screen)
    # The inherited notice commands submitted their autocomplete delimiter too.
    tui.send("Bb1a replace accepted text with retained draft", b"\x7f"*len("/a1-second-invalid ")+DRAFT.encode())
    tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden, "Bb1a draft before popup cancel")
    tui.send("Bb1a reopen history", b"\x12")
    tui.wait(lambda s: _bb1a_reverse(s, "", None, carets(), tui.screen.cursor.hidden), "Bb1a popup reopened")
    tui.send("Bb1a refilter before Esc", b"a1-")
    tui.wait(lambda s: _bb1a_reverse(s, "a1-", "/a1-third-invalid", carets(), tui.screen.cursor.hidden),
             "Bb1a popup query settled before cancel")
    tui.send("Bb1a Esc dismisses popup only", b"\x1b")
    screen = tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden
                      and tui.screen.cursor.x == len(DRAFT)+1, "Bb1a Esc preserves original draft and Input caret")
    tui.capture("35-bb1a-final-draft", screen)


def _bb1b_frame(screen, hidden, draft, title, palette=False):
    """The same Stage geometry at all sizes, including the full composer."""
    shell = _bb1a_shell(screen, draft)
    if not shell or not hidden:
        return None
    rows, region = shell
    width = len(rows[0])
    w, h = ((width, region) if width < 100 else
            (width*9//10, min(region, max(5, region*85//100))))
    left, top = (width-w)//2, (region-h)//2
    box = tuple(row[left:left+w] for row in rows[top:top+h])
    prefix = "┌ "+title+" "
    if (len(box) < 5 or box[0] != prefix+"─"*(w-len(prefix)-1)+"┐"
            or not (box[-1] == "└"+"─"*(w-2)+"┘" or
                    (palette and re.fullmatch(r"└ [1-9]\d*/[1-9]\d* ─+┘", box[-1])))
            or any(not (r.startswith("│") and r.endswith("│")) for r in box[1:-1])):
        return None
    return box


def _bb2a_palette(screen, query, position, mode, caret_cells, hidden, draft=DRAFT):
    title = "Commands /" if query.startswith("/") and mode != "empty" else "Command Palette"
    box = _bb1b_frame(screen, hidden, draft, title, palette=True)
    if not box:
        return None
    content = [row[1:-1].strip() for row in box[1:-1] if row[1:-1].strip()]
    if (len(content) < 3 or content[0] != ("> "+query).rstrip()
            or not all(key in content[-1] for key in ("Up/Down", "Enter", "Esc"))):
        return None
    results = content[1:-1]
    if mode == "empty":
        if results != ["No matches"]:
            return None
    elif (not results or results[0] == "No matches" or len(results[0].split()) < 2 or
          (mode == "filtered" and results[0].split()[0] != "/ml")):
        return None
    rows, region = _bb1a_shell(screen, draft)
    top, left = (region-len(box))//2, (len(rows[0])-len(box[0]))//2
    if {(x, y) for x, y in caret_cells if y == top+1} != {(left+3+position, top+1)}:
        return None
    return box


def _bb2a_search(screen, query, position, count, caret_cells, hidden, draft=""):
    stage = _bb1a_search(screen, query, count, hidden, draft)
    return stage if (stage and {(x, y) for x, y in caret_cells if y == 0}
                     == {(8+position, 0)}) else None


def _bb2a_leg(tui):
    """Both real palette hosts; local Search calm jumps/Back and history editing."""
    def palette(query, position, mode):
        return lambda s: _bb2a_palette(s, query, position, mode, _reversed_cells(tui), tui.screen.cursor.hidden)
    tui.send("Bb2a palette", b"\x10")
    screen = tui.wait(palette("", 0, "some"), "Bb2a complete unfiltered palette with in-widget caret")
    tui.capture("36-bb2a-palette-unfiltered", screen)
    for label, data, query, position, mode in [
        ("filtered", b"\x1b[200~/ml\x1b[201~", "/ml", 3, "filtered"),
        ("caret", b"\x01\x1b[C", "/ml", 1, "filtered"),
        ("pasted", b"\x1b[200~~\x1b[201~", "/~ml", 2, "empty"),
        ("killed", b"\x0b", "/~", 2, "empty"),
        ("cleared", b"\x15", "", 0, "some"),
    ]:
        tui.send("Bb2a palette "+label, data)
        screen = tui.wait(palette(query, position, mode), "Bb2a settled palette "+label+" and actual rows")
        tui.capture("37-bb2a-palette-"+label, screen)
    tui.send("Bb2a palette close", b"\x1b")
    tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden, "Bb2a exact palette draft")
    if tui.tag == "attached":
        return
    tui.send("Bb2a empty composer for Search's legacy opener", b"\x15")
    before = tui.wait(lambda s: _bb1a_base(s, "") and not tui.screen.cursor.hidden, "Bb2a pre-search Stage")
    before_stage = _bb1a_base(before, "")
    tui.capture("38-bb2a-before-search", before)
    def search(query, position, count):
        return lambda s: _bb2a_search(s, query, position, count, _reversed_cells(tui), tui.screen.cursor.hidden)
    tui.send("Bb2a real Search", b"\x06")
    tui.wait(search("", 0, "0/0"), "Bb2a Search Typing's actual caret")
    tui.send("Bb2a pasted Search content", b"\x1b[200~A2b\x1b[201~")
    filtered = tui.wait(search("A2b", 3, "1/2"), "Bb2a pasted content keeps the calm jump")
    filtered_stage = _bb1a_search(filtered, "A2b", "1/2", True)
    assert filtered_stage[1:] != before_stage[1:], "content really changes the rendered owning Stage"
    tui.capture("39-bb2a-search-content", filtered)
    for label, data, query, position, count in [
        ("caret", b"\x01\x1b[C", "A2b", 1, "1/2"),
        ("pasted", b"\x1b[200~x\x1b[201~", "Ax2b", 2, "No matches found"),
        ("refiltered", b"\x08", "A2b", 1, "1/2"),
    ]:
        tui.send("Bb2a Search "+label, data)
        screen = tui.wait(search(query, position, count), "Bb2a Search "+label+" caret and counter")
        assert _bb1a_search(screen, query, count, True)[1:] == filtered_stage[1:]
        tui.capture("40-bb2a-search-"+label, screen)
    tui.send("Bb2a commit and navigate", b"\x05\rn")
    navigated = tui.wait(lambda s: _bb1a_match(s, tui.screen.cursor.hidden), "Bb2a actual second match")
    tui.send("Bb2a Navigating caret-only returns to Typing without navigation", b"\x01")
    screen = tui.wait(search("A2b", 0, "2/2"), "Bb2a caret-only edit does not rescan")
    assert _bb1a_search(screen, "A2b", "2/2", True)[1:] == _bb1a_match(navigated, True)[1:]
    tui.capture("41-bb2a-search-navigating-caret", screen)
    tui.send("Bb2a exact Search Back", b"\x1b")
    screen = tui.wait(lambda s: _bb1a_base(s, "") == before_stage and not tui.screen.cursor.hidden,
                      "Bb2a Esc restores exact pre-search rows")
    tui.capture("42-bb2a-search-restored", screen)
    tui.send("Bb2a restore interrupted draft", DRAFT.encode())
    tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden, "Bb2a unchanged draft")
    def reverse(query, position, selected):
        return lambda s: _bb1a_reverse(s, query, selected, _reversed_cells(tui),
                                      tui.screen.cursor.hidden, position=position)
    tui.send("Bb2a real ReverseSearch", b"\x12")
    tui.wait(reverse("", 0, None), "Bb2a ReverseSearch owns the sole visible caret")
    for label, data, query, position, selected in [
        ("filtered", b"\x1b[200~a1-\x1b[201~", "a1-", 3, "/a1-third-invalid"),
        ("caret", b"\x01\x1b[C", "a1-", 1, "/a1-third-invalid"),
        ("pasted", b"\x1b[200~x\x1b[201~", "ax1-", 2, None),
        ("refiltered", b"\x08", "a1-", 1, "/a1-third-invalid"),
    ]:
        tui.send("Bb2a ReverseSearch "+label, data)
        screen = tui.wait(reverse(query, position, selected), "Bb2a settled ReverseSearch "+label)
        tui.capture("43-bb2a-reverse-"+label, screen)
    tui.send("Bb2a ReverseSearch Back", b"\x1b")
    screen = tui.wait(lambda s: _bb1a_base(s, DRAFT) and not tui.screen.cursor.hidden,
                      "Bb2a history field closes without modifying the composer")
    tui.capture("44-bb2a-final-draft", screen)


@pytest.mark.parametrize("evidence_override", (None, "external-evidence"))
def test_scratch_paths_are_portable_and_socket_bounded(monkeypatch, evidence_override):
    """Filesystem-only controls: no binary resolution, server, socket or TUI."""
    with tempfile.TemporaryDirectory(prefix="r214-paths-", dir=os.path.expanduser("~")) as directory:
        root = Path(directory)
        home = root / "nondeveloper-home"
        home.mkdir()
        monkeypatch.setenv("HOME", str(home))
        monkeypatch.delenv("RUSTAIN_CAPTURE_EVIDENCE_DIR", raising=False)
        for tmp in (root / "tmp", root / ("long-temporary-root-"*6)):
            tmp.mkdir()
            monkeypatch.setenv("TMPDIR", str(tmp))
            monkeypatch.setattr(tempfile, "tempdir", None)
            module = runpy.run_path(__file__, run_name="modal_stack_path_control")
            scratch, evidence = module["SCRATCH"], module["DEFAULT_EVIDENCE"]
            assert evidence.is_relative_to(tmp)
            assert module["_evidence_parent"]() == evidence.resolve()
            socket_path = tmp / "r214-12345678/a/data/daemons" / ("0"*16+".sock")
            assert scratch == (tmp if len(os.fsencode(socket_path)) < 108 else Path("/tmp"))
            assert not scratch.is_relative_to(home)
            evidence.mkdir(parents=True)
            with tempfile.TemporaryDirectory(prefix="r214-", dir=scratch) as workspace:
                for tag in ("l", "a"):
                    ws = Path(workspace) / tag
                    (ws / "data/daemons").mkdir(parents=True)
                    assert len(os.fsencode(ws / "data/daemons" / ("0"*16+".sock"))) < 108
            if evidence_override is not None:
                override = root / evidence_override
                monkeypatch.setenv("RUSTAIN_CAPTURE_EVIDENCE_DIR", str(override))
                expected_parent = override.resolve()
            else:
                expected_parent = evidence.resolve()
            assert module["_evidence_parent"]() == expected_parent
            assert module["SCRATCH"] == scratch, "evidence override must not relocate sockets"
            assert module["_smoke_paths"]() == (scratch, expected_parent)
            monkeypatch.delenv("RUSTAIN_CAPTURE_EVIDENCE_DIR", raising=False)


def _run_modal_stack_smoke():
    binary = harness._resolve_binary()[0].resolve()
    assert binary.is_file() and "debug" in binary.parts and "release" not in binary.parts, binary
    scratch, parent = _smoke_paths()
    parent.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="21-4-bb1a-", dir=parent))
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    manifest = {"binary": str(binary), "sha256": digest, "bytes": binary.stat().st_size, "viewport": [80, 24],
                "started_at": datetime.now(timezone.utc).isoformat(), "result": "RUNNING",
                "legs": ["local", "attached"], "story_parts": ["A1", "A2a", "A2b", "Ba", "Bb1a", "Bb2a"]}
    errors, posts = queue.Queue(), []
    held, release = threading.Event(), threading.Event()
    request_lock = threading.Lock()
    try:
        with ExitStack() as stack:
            class Handler(BaseHTTPRequestHandler):
                protocol_version = "HTTP/1.1"
                def log_message(self, *_args):
                    pass
                def reply(self, data):
                    self.send_response(200); self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
                def do_GET(self):
                    self.reply(b"{}" if self.path.split("?", 1)[0] == "/api.json" else b'{"data":[{"id":"claude-sonnet-4-6","type":"model","display_name":"Claude Sonnet 4.6","created_at":"2025-01-01T00:00:00Z"}],"has_more":false}')
                def do_POST(self):
                    try:
                        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                        probe = body.get("max_tokens") == 1 and "stream" not in body
                        with request_lock:
                            posts.append({"kind": "probe" if probe else "turn",
                                          "max_tokens": body.get("max_tokens"), "stream": body.get("stream", False)})
                            turn = sum(post["kind"] == "turn" for post in posts)
                        if probe:
                            self.reply(b'{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}')
                            return
                        assert body.get("stream") is True and TURN in json.dumps(body.get("messages", []))
                        assert turn <= 1, "unexpected extra real turn"
                        reply = SEARCH_REPLY
                        if turn == 1:
                            held.set()
                            assert release.wait(90), "held model turn was never released"
                        events = [
                            {"type": "message_start", "message": {"usage": {"input_tokens": 5}}},
                            {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
                            {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": reply}},
                            {"type": "content_block_stop", "index": 0},
                            {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}},
                            {"type": "message_stop"},
                        ]
                        data = "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events).encode()
                        self.send_response(200)
                        self.send_header("Content-Type", "text/event-stream")
                        self.send_header("Transfer-Encoding", "chunked")
                        self.end_headers()
                        self.wfile.write(f"{len(data):x}\r\n".encode()+data+b"\r\n0\r\n\r\n")
                        self.wfile.flush()
                    except BaseException:
                        errors.put(traceback.format_exc()); self.send_error(500)
            server = ThreadingHTTPServer(("127.0.0.1", 0), Handler); server.daemon_threads = True
            thread = threading.Thread(target=server.serve_forever, daemon=True); thread.start()
            def close_server():
                release.set()
                server.shutdown(); server.server_close(); thread.join(timeout=5)
                assert not thread.is_alive()
            stack.callback(close_server)
            scratch.mkdir(parents=True, exist_ok=True)
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r214-", dir=scratch)))
            # HOME holds the per-user config dir: outside /tmp and the workspace.
            home = Path(stack.enter_context(tempfile.TemporaryDirectory(
                prefix=".r214-home-", dir=harness.PROTECTED_DATA_PARENT)))
            origin = f"http://127.0.0.1:{server.server_port}"
            def environment(tag, ws, data):
                config = ws / ".rustain"; config.mkdir(parents=True)
                settings = "[notifications]\ninfo_ttl_secs = 30\n"
                if tag == "local":
                    settings += ('\n[budget]\ndaily_limit_usd = 0.000001\n'
                                 '\n[pricing."claude-sonnet-4-6"]\ninput_per_million = 3.0\noutput_per_million = 15.0\n')
                (ws / ".env").write_text(""); (config / "config.toml").write_text(settings)
                return {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LANG": "C.UTF-8", "TERM": "xterm-256color",
                        "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "xdg-data"),
                        "XDG_CACHE_HOME": str(root / "cache"), "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(config), "RUSTAIN_DATA_DIR": str(data),
                        "RUSTAIN_LOG_PATH": str(evidence / f"{tag}.runtime.log"), "RUST_LOG": "debug",
                        "ANTHROPIC_API_KEY": KEY, "ANTHROPIC_BASE_URL": origin, "RUSTAIN_MODELS_DEV_URL": origin, "NO_PROXY": "*"}
            for tag in ("local", "attached"):
                ws = root / ("l" if tag == "local" else "a")
                # D-44: leased private data root outside the workspace and /tmp, one per host,
                # shared by that host's daemon and TUI, removed after both stop.
                data = Path(stack.enter_context(tempfile.TemporaryDirectory(
                    prefix=".r214-", dir=harness.PROTECTED_DATA_PARENT)))
                env = environment(tag, ws, data)
                assert len(os.fsencode(data / "daemons" / ("0"*16+".sock"))) < 108
                if tag == "attached":
                    daemon_env = {**env, "RUSTAIN_LOG_PATH": str(evidence / "daemon.runtime.log")}
                    _daemon(stack, binary, ws, daemon_env, evidence)
                tui = _Terminal(stack, binary, ["--new"] if tag == "local" else ["daemon", "attach"], ws, env, evidence, tag, errors)
                _leg(tui, held, release)
        assert errors.empty(), list(errors.queue)
        assert held.is_set() and release.is_set()
        assert sum(post["kind"] == "turn" for post in posts) == 1, posts
        logs = sorted(evidence.glob("*.runtime.log.*"))
        for tag in ("local", "attached", "daemon"):
            assert any(p.name.startswith(tag+".runtime.log.") and re.fullmatch(r"\d{4}-\d{2}-\d{2}", p.suffix[1:]) for p in logs), f"missing dated {tag} debug log"
        (evidence / "requests.json").write_text(json.dumps(posts, indent=2)+"\n")
        for path in evidence.iterdir():
            assert KEY.encode() not in path.read_bytes(), f"credential leaked to {path.name}"
        assert hashlib.sha256(binary.read_bytes()).hexdigest() == digest, "binary changed during capture"
        manifest["result"] = "PASS"
    except BaseException:
        manifest["result"] = "FAIL"; (evidence / "failure.txt").write_text(traceback.format_exc())
        raise
    finally:
        manifest["completed_at"] = datetime.now(timezone.utc).isoformat()
        (evidence / "run.json").write_text(json.dumps(manifest, indent=2)+"\n")
        label = "NATIVE_21_4_BB1A_EVIDENCE"
        print(f"{label}={evidence}", flush=True)


def test_modal_stack_a1_a2a_local_and_attached_80x24():
    _run_modal_stack_smoke()
