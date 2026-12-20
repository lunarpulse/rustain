"""Shared driver and checker logic for the J10 scene capture (story 19.26).

Composition only: eight real daemons and eight real attached terminals on one host,
a deterministic local model provider, and the product's own front doors. Nothing
here writes a journal, calls a socket or injects an event; every witness is read
back from what a product process painted, journaled, logged or sent.
"""
from __future__ import annotations

import base64
import fnmatch
import hashlib
import json
import ssl
import uuid
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import ExitStack

import harness
from harness import StructuralTUI, room_events, send_pty_command, stop_process_group
from decision_frame_helpers import has_row, rows
from test_story_19_21_act1_distribution import _open_decision as open_decision
from fixtures.scene_provider import SceneStub
from test_story_19_21b_conflict_flag import _ObservedHost, _tls_material

ROSTER = ("lena-po", "marcus-arch", "jun-dev", "aisha-dev", "tom-dev", "yuki-dev", "nina-ux", "sami-qa")
ROLES = {
    "lena-po": "product-owner", "marcus-arch": "architect", "jun-dev": "developer",
    "aisha-dev": "developer", "tom-dev": "developer", "yuki-dev": "developer",
    "nina-ux": "ux-designer", "sami-qa": "qa",
}
SCENE = Path(__file__).parent / "journeys/j10/scenes/19-26-j10-v1.json"
SCENE_VERSION = "19-26-j10-v1"
ADR_FIXTURE = Path(__file__).parent / "journeys/j10/fixtures/ADR-047.md"

# Individual (a2a-interaction.toml) settings: the scene's distinct member settings.
INDIVIDUAL = {
    "tom-dev": ("notify-and-auto", "immediate", "status"),
    "aisha-dev": ("notify-and-draft", "immediate", "none"),
    "yuki-dev": ("notify-and-wait", "immediate", "minimal"),
    "jun-dev": ("notify-and-wait", "immediate", "status"),
    "marcus-arch": ("notify-and-wait", "immediate", None),
}
DEFAULT_INDIVIDUAL = ("notify-and-wait", "immediate", None)
# Team agreement on every host: status requests wait for the human; design updates may be at most drafted.
TEAM_POLICY = (
    '[team.overrides.status_request]\nresponse_mode = "notify-and-wait"\n\n'
    '[team.overrides.design_update]\nresponse_mode = "notify-and-draft"\n'
)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_path(path: Path) -> str:
    return harness.sha256_file(path)


def wait(predicate, diagnostic, timeout=45.0):
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value:
            return value
        assert time.monotonic() < deadline, diagnostic() if callable(diagnostic) else diagnostic
        time.sleep(0.05)


def squash(text: str) -> str:
    return " ".join(text.replace("│", " ").split())


def wait_inert(tui, timeout=30.0):
    """A decision frame ignores keys during its first-paint window: wait 600 ms of no change."""
    deadline = time.monotonic() + timeout
    previous = since = None
    while True:
        text = re.sub(r"\b\d+[smh]\b", "", tui.get_screen_text())
        now = time.monotonic()
        assert now < deadline, "screen never became inert:\n" + tui.get_screen_text()
        if text != previous:
            previous, since = text, now
        elif now - since >= 0.6:
            return


class World:
    """Eight persistent persona workspaces, daemons and attached terminals."""

    def __init__(self, binary: Path, columns: int, rows_: int, root: Path, scene: Path = SCENE,
                 client_binary: Path | None = None):
        self.binary = binary
        self.client_binary = client_binary
        self.columns, self.rows = columns, rows_
        self.root = root
        self.scene = scene
        self.stack = ExitStack()
        self.stub: SceneStub | None = None
        self.data_root = Path(tempfile.mkdtemp(prefix=".rustain_rc_data_", dir=Path.home()))
        self.stack.callback(__import__("shutil").rmtree, self.data_root, ignore_errors=True)
        self.workspaces = {a: root / a for a in ROSTER}
        self.homes = {a: self.data_root / ("home-" + a) for a in ROSTER}
        self.data = {a: self.data_root / a for a in ROSTER}
        self.reservations: dict[str, socket.socket] = {}
        self.ports: dict[str, int] = {}
        self.env: dict[str, dict] = {}
        self.daemons: dict[str, subprocess.Popen] = {}
        self.hosts: dict[str, _ObservedHost] = {}
        self.tuis: dict[str, StructuralTUI] = {}
        self.sessions = 0
        self.snapshots: list[tuple[str, str, str]] = []  # (alias, name, screen)

    # ── composition ────────────────────────────────────────────────────

    def endpoint(self, alias):
        """The URL every peer uses: an observing TLS forwarder in front of the daemon."""
        return f"https://127.0.0.1:{self.hosts[alias].port}/"

    def prepare(self, team_policy: str | None = None, extra_policy: dict | None = None):
        # The product collapses every loopback caller to one principal; attributed hosts need TLS,
        # bound peer keys and pinned Ed25519 identities (the 19.21b conflict capture's composition).
        ca, cert, key = _tls_material(self.root)
        self.ca = ca
        tls_context = ssl.create_default_context(cafile=str(ca))
        self.stub = self.stack.enter_context(SceneStub(self.scene, self.root / "requests.jsonl"))
        pins = {}
        for alias in ROSTER:
            for path in (self.workspaces[alias], self.homes[alias], self.data[alias]):
                path.mkdir(parents=True, exist_ok=True)
            host = _ObservedHost(cert, key, tls_context)
            # A peer that is down at boot makes the forwarder's backend call fail: that is the scene, not noise.
            host.server.handle_error = lambda *_args, **_kwargs: None
            self.hosts[alias] = host
            self.stack.callback(host.close)
            reservation = socket.socket()
            reservation.bind(("0.0.0.0", 0))
            self.ports[alias] = reservation.getsockname()[1]
            self.reservations[alias] = reservation
            host.backend = f"https://127.0.0.1:{self.ports[alias]}"
            identity_key = self.data[alias] / "peer-identity.pkcs8.der"
            subprocess.run(["openssl", "genpkey", "-algorithm", "ED25519", "-outform", "DER",
                            "-out", str(identity_key)], check=True, capture_output=True, timeout=30)
            identity_key.chmod(0o600)
            public = subprocess.run(["openssl", "pkey", "-inform", "DER", "-in", str(identity_key),
                                     "-pubout", "-outform", "DER"], check=True, capture_output=True,
                                    timeout=30).stdout
            assert public.startswith(bytes.fromhex("302a300506032b6570032100")) and len(public) == 44
            pins[alias] = base64.urlsafe_b64encode(public[-32:]).decode().rstrip("=")
        self.pins = pins
        self.stack.callback(self._release_reservations)
        self.stack.callback(harness._CONFIG_COPIES.clear)
        key_names = {alias: "J10_" + alias.upper().replace("-", "_") + "_KEY" for alias in ROSTER}
        credentials = {name: "capture-" + uuid.uuid4().hex for name in key_names.values()}
        for alias in ROSTER:
            config = self.workspaces[alias] / ".rustain"
            config.mkdir()
            (config / "a2a.json").write_text(json.dumps({
                "server": {"admission": "allow", "advertisedHost": f"127.0.0.1:{self.hosts[alias].port}",
                           "tls": {"cert": str(cert), "key": str(key)}, "threadReads": "credential-scoped",
                           "peerKeys": {key_names[peer]: peer for peer in ROSTER if peer != alias},
                           "requirePeerBinding": True},
                "agents": {peer: {"url": self.endpoint(peer), "auth": key_names[alias], "caCert": str(ca),
                                  "pinnedKey": {"alg": "EdDSA", "x": pins[peer]}, "role": ROLES[peer]}
                           for peer in ROSTER if peer != alias},
            }))
            mode, urgency, detail = (extra_policy or {}).get(alias) or INDIVIDUAL.get(alias, DEFAULT_INDIVIDUAL)
            policy = f'[interaction.defaults]\nresponse_mode = "{mode}"\nnotification = "{urgency}"\n'
            if detail:
                policy += f'status_detail_minimum = "{detail}"\n'
            (config / "a2a-interaction.toml").write_text(policy)
            if team_policy:
                (config / "team-policy.toml").write_text(team_policy)
            (config / "config.toml").write_text('[permissions]\nalways_tools = ["Read"]\n')
            self.env[alias] = {
                **os.environ, **self.stub.env("scene-" + alias, self.homes[alias]), **credentials,
                "TERM": "xterm-256color", "RUST_LOG": "debug",
                # The product refuses an operator config directory the agent can write.
                "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(config),
                "RUSTAIN_DATA_DIR": str(self.data[alias]),
                "RUSTAIN_LOG_PATH": str(self.root / (alias + ".runtime.log")),
            }
        self.tls_context = tls_context
        # The OLD decision Marcus's agent will really edit; nothing writes it again.
        (self.workspaces["marcus-arch"] / "ADR-047.md").write_bytes(ADR_FIXTURE.read_bytes())
        # Production socket: <data-dir>/daemons/<16 chars>.sock; AF_UNIX limit is ~108.
        assert len(str(self.data["marcus-arch"] / "daemons" / ("a" * 16 + ".sock"))) <= 100

    def _release_reservations(self):
        for reservation in self.reservations.values():
            reservation.close()
        self.reservations.clear()

    def start_daemon(self, alias, generation=0, wait_card=True):
        log_path = self.root / f"{alias}.daemon-{generation}.log"
        log = self.stack.enter_context(log_path.open("w"))
        reservation = self.reservations.pop(alias, None)
        if reservation is not None:
            reservation.close()
        process = subprocess.Popen(
            [str(self.binary), f"--serve-a2a=0.0.0.0:{self.ports[alias]}", "daemon", "start", "--foreground"],
            cwd=self.workspaces[alias], env=self.env[alias], stdout=log,
            stderr=subprocess.STDOUT, start_new_session=True)
        self.stack.callback(stop_process_group, process)
        self.daemons[alias] = process

        def ready():
            assert process.poll() is None, log_path.read_text()
            try:
                with urllib.request.urlopen(self.hosts[alias].backend + "/.well-known/agent-card.json",
                                            context=self.tls_context, timeout=1) as reply:
                    return reply.status == 200
            except (OSError, urllib.error.URLError):
                return False

        if wait_card:
            wait(ready, log_path.read_text)
        return process

    def runtime_log(self, alias) -> str:
        return "\n".join(path.read_text(errors="replace")
                         for path in sorted(self.root.glob(f"{alias}.runtime.log*")))

    def start_tui(self, alias) -> StructuralTUI:
        tui = StructuralTUI(
            fresh=False, build=False, workspace=self.workspaces[alias], allowed_tools=["Read"],
            extra_args=["daemon", "attach"], binary=self.client_binary or self.binary,
            env_overrides=self.env[alias], timeout=30)
        tui.start()
        tui.child.delaybeforesend = 0
        raw = self.root / f"{alias}-attached-{self.sessions}.terminal.txt"
        self.sessions += 1
        tui.child.logfile_read = self.stack.enter_context(raw.open("w"))
        self.stack.callback(tui.stop)  # runs before the raw log closes
        assert tui.wait_for_screen("Ready", timeout=30), tui.get_screen_text()
        self.tuis[alias] = tui
        return tui

    def close(self):
        self.stack.close()

    # ── product observations ───────────────────────────────────────────

    def events(self, alias, name):
        return room_events(self.workspaces[alias], name)

    def turns(self, alias):
        return [r for r in self.stub.rows() if r.get("persona") == "scene-" + alias and "turn" in r]

    def snap(self, alias, name):
        screen = self.tuis[alias].get_screen_text()
        self.snapshots.append((alias, name, screen))
        return screen

    def team_log(self, alias) -> dict:
        result = subprocess.run([str(self.binary), "team", "log", "--json"], cwd=self.workspaces[alias],
                                env=self.env[alias], text=True, capture_output=True, timeout=60, check=True)
        return json.loads(result.stdout)

    # ── operator controls ──────────────────────────────────────────────

    def command(self, alias, text):
        send_pty_command(self.tuis[alias], text)

    def consent(self, alias, key="y"):
        """The receiving operator allows a first-contact sender from the actual consent frame."""
        tui = self.tuis[alias]
        open_decision(tui, "Decision: Peer consent", timeout=45)
        wait_inert(tui)
        tui.send(key)

    def received(self, alias, marker):
        return [e for e in self.events(alias, "recipient_item_received") if marker in e.get("content", "")]

    def await_arrival(self, alias, marker, timeout=60.0, consent="a"):
        """Wait for the product to journal the item; allow a first-contact sender on its real consent frame.

        Returns the journal event. The consent frame is a decision the receiving operator makes
        (`a` always allow / `y` once); arrival itself is read from the recipient's own journal.
        """
        tui = self.tuis[alias]
        deadline = time.monotonic() + timeout
        probed = 0.0
        while True:
            found = self.received(alias, marker)
            if found:
                return found[0]
            now = time.monotonic()
            assert now < deadline, f"{alias}: no arrival of {marker!r}\n" + tui.get_screen_text()
            screen = tui.get_screen_text()
            if any("┌" in line and "Decision: Peer consent" in line for line in screen.splitlines()):
                wait_inert(tui)
                tui.send(consent)
                time.sleep(0.5)
            elif "Needs you (" in screen and now - probed > 3:
                probed = now
                try:
                    open_decision(tui, "Decision: Peer consent", timeout=12)
                except (AssertionError, TimeoutError):
                    if "Needs you ›" in tui.get_screen_text():
                        tui.send("\x1b")
                    continue
                wait_inert(tui)
                tui.send(consent)
            else:
                time.sleep(0.1)

    def open_item(self, alias):
        """Present the current recipient-draft frame and return its item id via the item surface."""
        tui = self.tuis[alias]
        open_decision(tui, "Decision: Recipient draft", timeout=45)
        wait_inert(tui)
        return tui.get_screen_text()

    def view_item(self, alias) -> str:
        tui = self.tuis[alias]
        self.open_item(alias)
        tui.send("v")
        assert tui.wait_for_screen("item actions ·", timeout=15)
        screen = tui.get_screen_text()
        match = re.search(r"item actions · (ri_[A-Za-z0-9_-]+)", screen)
        assert match, screen
        return match.group(1)

    def reset_ui(self, alias, deadline=20.0):
        """Close every overlay the operator opened (thread view, Needs-you list); decisions stay pending."""
        tui = self.tuis[alias]
        end = time.monotonic() + deadline
        while True:
            lines = tui.get_screen_text().splitlines()
            overlay = any(l.startswith(("┌Thread", "┌ Thread", "┌ Needs you ─", "┌ Needs you ›")) for l in lines)
            # An unanswered recipient draft is deferred (it stays queued, undecided) so the composer is free.
            draft = any(l.startswith("┌ Decision: Recipient draft") for l in lines)
            if not overlay and not draft:
                return
            assert time.monotonic() < end, tui.get_screen_text()
            if draft:
                wait_inert(tui)
            tui.send("\x1b")
            time.sleep(0.4)

    def close_view(self, alias):
        tui = self.tuis[alias]
        tui.send("\x1b")
        wait(lambda: "item actions ·" not in tui.get_screen_text(), tui.get_screen_text, 15)

    def approve_proposal(self, alias, expect_to=None, key="y"):
        tui = self.tuis[alias]
        open_decision(tui, "Decision: Team proposal", timeout=45)
        wait_inert(tui)
        screen = tui.get_screen_text()
        if expect_to:
            assert expect_to in squash(screen), screen
        tui.send(key)
        return screen


# ══════════════════════════════════════════════════════════════════════
# Evidence model: every claim is a witness read from a product surface.
# ══════════════════════════════════════════════════════════════════════

# A witness whose kind is not here (scripted dialogue, fixture bytes) can never carry a beat.
PRODUCT_KINDS = frozenset({
    "journal", "team_log", "painted", "http_ledger", "thread_pull", "runtime_log", "file", "provider_log",
})
SCRIPTED_KINDS = frozenset({"scripted", "fixture"})
FORBIDDEN_IN_RECEIPT = (
    re.compile(r"/home/[A-Za-z0-9_.-]+"), re.compile(r"/tmp/r19-26-"), re.compile(r"/mnt/build"),
    re.compile(r"capture-[0-9a-f]{32}"), re.compile(r"BEGIN [A-Z ]*PRIVATE KEY"),
    re.compile(r"\.rustain_rc_data_"), re.compile(r"\.rtc_[A-Za-z0-9_]+"),
)


def evaluate(expect: dict, value) -> bool:
    """Recompute a witness verdict from its recorded value; a hand-edited value cannot stay green."""
    op, arg = expect.get("op"), expect.get("arg")
    if op == "equals":
        return value == arg
    if op == "contains":
        return isinstance(value, str) and arg in value
    if op == "contains_all":
        return isinstance(value, str) and all(part in value for part in arg)
    if op == "absent":
        return isinstance(value, str) and arg not in value
    if op == "count":
        return isinstance(value, int) and value == arg
    if op == "true":
        return value is True
    if op == "nonempty":
        return bool(value)
    if op == "absent_any":
        return isinstance(value, str) and not any(token in value for token in arg)
    if op == "includes":
        return isinstance(value, list) and arg in value
    if op == "sorted_equals":
        return isinstance(value, list) and sorted(value) == sorted(arg)
    return False


class Recorder:
    """Collects beats, witnesses and negative controls; a witness is checked when it is recorded."""

    def __init__(self, run_id: str, viewport: str):
        self.run_id, self.viewport = run_id, viewport
        self.beats: dict[str, dict] = {}
        self.correlations: list[dict] = []

    def beat(self, beat_id: str, act: str, title: str):
        self.beats[beat_id] = {"act": act, "title": title, "witnesses": [], "negatives": []}

    def _add(self, bucket, beat_id, persona, key, kind, value, expect, screens, derive=None):
        assert beat_id in self.beats, beat_id
        row = {"persona": persona, "key": key, "kind": kind, "run": self.run_id, "value": value,
               "expect": expect, "screens": list(screens), "ok": evaluate(expect, value), "derive": derive}
        self.beats[beat_id][bucket].append(row)
        assert row["ok"], f"{beat_id}/{persona}/{key}: observed {value!r} violates {expect}"

    def w(self, beat_id, persona, key, kind, value, expect, screens=(), derive=None):
        self._add("witnesses", beat_id, persona, key, kind, value, expect, screens, derive)

    def negative(self, beat_id, persona, key, kind, value, expect, screens=(), derive=None):
        """A control that must NOT have happened (non-delivery, disclosure, inferred outcome)."""
        self._add("negatives", beat_id, persona, key, kind, value, expect, screens, derive)

    def same(self, beat_id, a, b, note):
        """Two witnesses, observed on different hosts, that must carry one product fact (an item id)."""
        self.correlations.append({"beat": beat_id, "a": list(a), "b": list(b), "note": note})


def compact(text: str) -> str:
    return " ".join(text.replace("│", " ").split())


def clean_screen(text: str) -> str:
    """Screens are retained as painted; only trailing blanks and run-specific locations go."""
    return "\n".join(line.rstrip() for line in text.splitlines())


# ══════════════════════════════════════════════════════════════════════
# The scene: boot, seven acts, Resolution.
# ══════════════════════════════════════════════════════════════════════

from test_story_19_21_act1_distribution import (  # noqa: E402  (established paging helpers)
    _chat_pages, _command, _surface_pages, _wait_for_marker,
)

STORY_MARK, HOLD_MARK = "J10-ACT1-STORY-LIST", "J10-HOLDERS"
CONSULT_MARK, ANSWER = "J10-CONSULT-BYTES", "J10-ANSWER Persist before publishing; retain pending queue ownership."
ADR_MARK, DESIGN_MARK, CONFLICT_MARK = "ADR047-J10-PERSIST-BEFORE-PUBLISH", "J10-DESIGN", "J10-CONFLICT-BYTES"
STATUS_MARK, BUG_MARK, FIX = "J10-STATUS", "J10-BUG", "J10-FIX PAY-8: webhook retry is now idempotent; PR #251 ready for re-test."
URGENT_MARK, DEFER_MARK, CONCERN = "J10-URGENT", "J10-DEFER", "J10-CONCERN PAY-8 hand-off drops the retry fix context."
POLICY_MARK, RETRO_MARK = "J10-POLICY", "J10-RETRO"
HOLDERS_SEND = (
    "/team send --type story_assignment --subject sprint-7-holders "
    "--stories PAY-7=jun-dev,PAY-8=tom-dev,PAY-9=yuki-dev,PAY-10=aisha-dev,UX-3=nina-ux,QA-2=sami-qa "
    "jun-dev,tom-dev,yuki-dev,aisha-dev,nina-ux,sami-qa " + HOLD_MARK +
    " sprint-7 holder record: acknowledge only what you hold."
)
DESIGN_SEND = ("/team send --type design_update --holders-of PAY-7,PAY-8 " + DESIGN_MARK +
               " checkout: show the card before the row is saved (PAY-7, PAY-8).")
URGENT_SEND = ("/team send --type story_assignment --subject urgent-pay-8 --stories PAY-8=yuki-dev "
               "yuki-dev,tom-dev " + URGENT_MARK + " PAY-8 moves from tom-dev to yuki-dev now; urgent.")
DEFER_SEND = ("/team send --type scope_change --subject pay-7-deferral --stories PAY-7 jun-dev " +
              DEFER_MARK + " PAY-7 is deferred: no holder this sprint.")
POLICY_SEND = ("/team send --type design_update jun-dev,tom-dev,aisha-dev " + POLICY_MARK +
               " the same design question to three peers: auto-reply on this?")
OTHERS = tuple(a for a in ROSTER)

BOARD_ROW = re.compile(
    r"[●✓✗⚠] ([a-z]+-[a-z]+)\s+(delivered|acknowledged|replied|declined|unreachable|[a-z ]{0,24}?)\s+"
    r"item (ri_[A-Za-z0-9_-]+) · arrival (\d+) · task (rustain-[0-9a-f-]+) · "
    r"(received|acknowledged|replied)(?: · (\d+) repl)?")


def thread_item(text: str, peer: str) -> str:
    match = re.search(r"thread · " + re.escape(peer) + r" · (ri_[A-Za-z0-9_-]+)", compact(text))
    return match.group(1) if match else ""


def parse_board(text: str) -> dict:
    """alias → {item, peer_state, replies} from the painted distribution board (union of its pages)."""
    rank = {"received": 0, "acknowledged": 1, "replied": 2}
    rows: dict[str, dict] = {}
    for match in BOARD_ROW.finditer(compact(text)):
        alias, _, item, _, _, state, replies = match.groups()
        row = {"item": item, "peer_state": state, "replies": int(replies or 0)}
        old = rows.get(alias)
        if old is None or (rank[state], row["replies"]) > (rank[old["peer_state"]], old["replies"]):
            rows[alias] = row
    return rows


def story_rows(event: dict, pins: dict) -> list:
    """Every story of a received list: key, holder kind, alias, and whether the bound peer is that alias's pinned identity."""
    rows_ = []
    for story in event["stories"]["stories"]:
        holder = story["holder"]
        rows_.append([story["key"], holder["kind"], holder.get("alias"),
                      holder.get("peer") == peer_id_of(pins[holder["alias"]]) if holder["kind"] == "Member" else None])
    return rows_


def joined_policy(journal: dict, marker: str) -> list:
    """The policy decision of the *delivered* task: surfaced row joined to the arrival by task id and bound peer."""
    out = []
    for arrival in journal.get("recipient_item_received", []):
        if marker not in arrival.get("content", ""):
            continue
        for surfaced in journal.get("peer_interaction_surfaced", []):
            tail = surfaced.get("task", "").rsplit("/t-", 1)[-1]
            try:
                task = base64.urlsafe_b64decode(tail + "=" * (-len(tail) % 4)).decode()
            except ValueError:
                continue
            if (task == arrival.get("task") and surfaced.get("peer") == arrival["address"].get("boundPeer")
                    and surfaced.get("provenance", {}).get("message_type") == arrival.get("message_type") == "design_update"):
                resp = surfaced["provenance"]["response"]
                out.append([resp["value"], resp["individual"], resp["team"], list(resp["source"])[0]])
    return out


def quoted_rows(screen: str) -> list[str]:
    """Only the quoted message rows (`││ …`) of a proposal frame; chrome and warnings are not body."""
    return [line[2:].rstrip().rstrip("│").strip() for line in screen.splitlines() if line.startswith("││")]


def body_width(screens: list[str]) -> int:
    """Physical text columns of the quoted rows: the span between the `││ ` margin and the right border, measured
    from the painted frame itself (0 when no row shows a right border, so no word split can be vouched for)."""
    return max((len(line) - 4 for screen in screens for line in screen.splitlines()
                if line.startswith("││") and line.endswith("│")), default=0)


def reviewed_matches(screens: list[str], body: str) -> bool:
    """The quoted review rows, in order, spell the approved body. Terminal wrapping may drop one space at a row
    break or split a word only where the row is filled to the right body border; spaces inside rows must match."""
    rows_ = merge_pages([quoted_rows(screen) for screen in screens])
    expected = " ".join(body.split())
    width = body_width(screens)
    pos = 0
    for index, row in enumerate(rows_):
        if not row:
            continue
        if expected[pos:pos + len(row)] != row:
            return False
        pos += len(row)
        if index + 1 < len(rows_):
            if expected[pos:pos + 1] == " ":
                pos += 1
            elif len(row) != width:
                return False   # a word may be split only by a full-width row
    return pos == len(expected)


def viewed_ids(text: str) -> list[str]:
    return re.findall(r"/team view (ri_[A-Za-z0-9_-]+)", text)


def retro_journals(events, aliases) -> dict:
    """The live journals `retro_expected` joins over: the arrival of each retro request and the replies answering it."""
    return {a: {kind: events(a, kind) for kind in ("recipient_item_received", "recipient_item_replied")} for a in aliases}


RETRO_ADDRESSED = ("jun-dev", "nina-ux", "yuki-dev", "sami-qa")


def retro_contributions(journals: dict, sender_pin: str):
    """(contributions, problems): each addressed participant must hold the Lena-bound J10-RETRO request and exactly one
    Lena-bound, human-decided retro reply answering it; a missing or misbound one is a problem naming the participant."""
    sender = peer_id_of(sender_pin)
    contributions, problems = [], []
    for alias in RETRO_ADDRESSED:
        rows_ = journals.get(alias, {})
        arrivals = [a for a in rows_.get("recipient_item_received", [])
                    if RETRO_MARK in a.get("content", "") and a.get("message_type") == "retro_request"
                    and a["address"].get("boundPeer") == sender]
        if len(arrivals) != 1:
            problems.append(f"{alias} holds {len(arrivals)} retro requests bound to the sender, not exactly one")
            continue
        item = arrivals[0]["address"]["item"]
        replies = [r for r in rows_.get("recipient_item_replied", [])
                   if r.get("answers") == item and r.get("kind") == {"type": "retro"}
                   and r.get("send_authorization") == "human-decided" and r["address"].get("boundPeer") == sender]
        if len(replies) != 1:
            problems.append(f"{alias} has {len(replies)} sender-bound, human-decided retro replies to its request, not exactly one")
            continue
        contributions.append(replies[0].get("retro") or {})
    return contributions, problems


def retro_expected(journals: dict, what: str, sender_pin: str):
    """What the aggregate must show: the contributions of the required bound replies (a decline carries no samples)."""
    contributions, _ = retro_contributions(journals, sender_pin)
    if what == "received":
        total: dict = {}
        for c in contributions:
            for kind, count in c.get("received", {}).items():
                total[kind] = total.get(kind, 0) + count
        return total
    samples = sorted(t for c in contributions for t in c.get("replyTimes" if what == "timing" else "ackTimes", []))
    return [retro_duration(samples[(len(samples) - 1) // 2]), len(samples)] if samples else None


def jc(marker: str) -> dict:
    return {"journal_count": {"event": "recipient_item_received", "contains": marker}}


RETRO_FOOTER = "This report contains only what was consented. It does not report who contributed, or how many."


def retro_duration(minutes: int) -> str:
    if minutes == 0:
        return "<1m"
    if minutes < 60:
        return f"{minutes}m"
    if minutes < 1440:
        return f"{minutes // 60}h {minutes % 60}m"
    return f"{minutes // 1440}d {(minutes % 1440) // 60}h"


def parse_retro_report(c: str) -> dict:
    """The aggregate report region of a painted board, split into its known rows; whatever remains is `leftover`."""
    region = c.split("Retrospective report · retro_request", 1)[1].split(" ^X l Messages", 1)[0]
    region = re.sub(r"^\s*attempted (?:just now|\S+ ago) ", "", region + " ").strip()
    received = re.search(r"Received items \(14 days\): (.*?)(?= Time to first reply:)", region)
    timing = re.search(r"Time to first reply: median (\S+(?: \d+[mh])?) · (\d+) repl(?:y|ies)", region)
    ack = re.search(r"Time to acknowledg\w*:? median (\S+(?: \d+[mh])?) · (\d+) acknowledgements?", region)
    shown = {}
    for part in (received.group(1).split(" · ") if received else []):
        kind, _, count = part.rpartition(" ")
        shown[kind] = int(count) if count.isdigit() else count
    leftover = region
    for piece in (received.group(0) if received else "", timing.group(0) if timing else "", ack.group(0) if ack else ""):
        leftover = leftover.replace(piece, "", 1)
    return {"region": region, "received": shown, "timing": [timing.group(1), int(timing.group(2))] if timing else None,
            "ack": [ack.group(1), int(ack.group(2))] if ack else None, "leftover": " ".join(leftover.split())}


def footprint(journal_rows: dict, ledger: dict, body_sha: str) -> dict:
    """Where one approved body landed: recipient journals (by content digest) and wire POSTs (by text digest)."""
    journal = {}
    for alias, rows in journal_rows.items():
        n = sum(1 for e in rows if sha256_bytes(e.get("content", "").encode()) == body_sha)
        if n:
            journal[alias] = n
    posts = {}
    for alias, rows in ledger.items():
        n = sum(1 for r in rows if r.get("method") == "POST" and body_sha in (r.get("text_sha256") or []))
        if n:
            posts[alias] = n
    return {"journal": journal, "posts": posts}


def peer_id_of(pin: str) -> str:
    """A bound peer id is a sha2-256 multihash (`1220`) of the pinned Ed25519 key."""
    return "1220" + hashlib.sha256(base64.urlsafe_b64decode(pin + "=" * (-len(pin) % 4))).hexdigest()


def merge_pages(pages: list[list[str]]) -> list[str]:
    merged: list[str] = []
    for rows_ in pages:
        k = min(len(merged), len(rows_))
        while k and merged[-k:] != rows_[:k]:
            k -= 1
        merged.extend(rows_[k:])
    return merged


def frame_rows(screen: str) -> list[str]:
    return [line.strip().strip("│").strip() for line in screen.splitlines() if line.startswith("│")]


class Scene:
    def __init__(self, world: World, rec: Recorder, scene_doc: dict):
        self.w, self.rec, self.doc = world, rec, scene_doc
        self.items: dict[str, dict] = {}   # label → {alias: item id}
        self.shots: list[str] = []

    # ── small product-facing helpers ───────────────────────────────────

    def shot(self, alias, name):
        self.w.snap(alias, name)
        return f"{alias}/{name}"

    def scripted(self, persona, nth):
        return self.doc["personas"]["scene-" + persona]["turns"][nth]

    def replies(self, alias, item):
        return [e for e in self.w.events(alias, "recipient_item_replied") if e["answers"] == item]

    def stripped(self, event):
        return {k: v for k, v in event.items() if k not in ("address", "via_node")}

    def view(self, alias, item, name=None):
        tui = self.w.tuis[alias]
        self.w.reset_ui(alias)
        self.w.command(alias, f"/team view {item}")
        wait(lambda: f"item actions · {item}" in tui.get_screen_text(), tui.get_screen_text, 45)
        wait_inert(tui)
        return self.shot(alias, name) if name else None

    def key_on_view(self, alias, key, until, diagnostic=None, timeout=45):
        tui = self.w.tuis[alias]
        tui.send(key)
        return wait(until, diagnostic or tui.get_screen_text, timeout)

    def board(self, alias, command, marker, name):
        tui = self.w.tuis[alias]
        self.w.reset_ui(alias)
        local: list = []
        _command(tui, command)
        _wait_for_marker(tui, marker, tui.get_screen_text)
        text = _chat_pages(tui, name, local)
        for _ in range(40):
            tui.send("\x1b[6~")
        time.sleep(0.4)
        bottom = tui.get_screen_text()
        for label, screen in local:
            self.w.snapshots.append((alias, label, screen))
        self.w.snapshots.append((alias, name + "-bottom", bottom))
        return text + "\n" + bottom, bottom, f"{alias}/{name}-*"

    def thread(self, viewer, peer, item, name):
        tui = self.w.tuis[viewer]
        self.w.reset_ui(viewer)
        _command(tui, "/clear")
        wait(lambda: f"thread · {peer}" not in tui.get_screen_text(), tui.get_screen_text, 30)
        _command(tui, f"/team thread {peer} {item}")
        assert tui.wait_for_screen(f"thread · {peer} ·", timeout=45), tui.get_screen_text()
        local: list = []
        text = _surface_pages(tui, name, local)
        for label, screen in local:
            self.w.snapshots.append((viewer, label, screen))
        return text, f"{viewer}/{name}-initial"

    def close_overlays(self):
        for alias in ROSTER:
            self.w.reset_ui(alias)

    def proposal(self, alias, prompt, recipients, ptype, body, name, pre_check=None):
        """The agent's proposal, inspected in full, then decided by the human `y`. Returns the sender action."""
        w = self.w
        tui = w.tuis[alias]
        w.reset_ui(alias)
        before = len(w.events(alias, "team_send_action_recorded"))
        w.command(alias, prompt)
        open_decision(tui, "Decision: Team proposal", timeout=60)
        wait_inert(tui)
        frame = self.shot(alias, name + "-proposal")
        text = frame_text = compact(tui.get_screen_text())
        assert "Nothing has been sent" in text, text
        assert ("To: " + ", ".join(recipients)) in text and ("Type: " + ptype) in text, text
        if pre_check:
            pre_check()
        tui.send("r")
        wait(lambda: "[Esc] Back" in tui.get_screen_text(), tui.get_screen_text, 30)
        pages, previous = [], None
        for index in range(30):
            screen = tui.get_screen_text()
            if screen == previous:
                break
            pages.append(screen)
            self.w.snapshots.append((alias, f"{name}-review-{index}", screen))
            previous = screen
            tui.send("\x1b[6~")
            time.sleep(0.15)
        # The quoted rows of the review, in order and normalised only for terminal wrapping, ARE the approved body.
        assert reviewed_matches(pages, body), f"review shows a different body:\n{merge_pages([quoted_rows(x) for x in pages])}"
        tui.send("\x1b")
        wait(lambda: "Awaiting your decision" in tui.get_screen_text() and "[Esc] Back" not in tui.get_screen_text(),
             tui.get_screen_text, 30)
        wait_inert(tui)
        assert len(w.events(alias, "team_send_action_recorded")) == before, "send happened before the human decision"
        tui.send("y")
        wait(lambda: len(w.events(alias, "team_send_action_recorded")) == before + 1, tui.get_screen_text, 60)
        action = w.events(alias, "team_send_action_recorded")[-1]
        assert action["body_bytes"] == len(body.encode()), (action["body_bytes"], len(body.encode()))
        assert [r["alias"] for r in action["recipients"]] == list(recipients)
        return {"action": action, "frame": frame, "frame_text": frame_text, "review": f"{alias}/{name}-review-0", "body": body,
                "recipients": list(recipients)}

    def settle(self, beat, sender, body, recipients, shots=()):
        """Reconcile one approved/typed send: every outbound POST and recipient item, for every host."""
        w = self.w
        sha = sha256_bytes(body.encode())

        def now():
            return footprint({a: w.events(a, "recipient_item_received") for a in ROSTER},
                             {a: w.hosts[a].requests() for a in ROSTER}, sha)
        want = {"journal": {a: 1 for a in recipients}, "posts": {a: 1 for a in recipients}}
        wait(lambda: now() == want, lambda: f"{now()} != {want}", 90)
        time.sleep(1.0)  # a duplicate would land within this window; the footprint must not change
        got = now()
        self.rec.w(beat, sender, "delivery_reconciled", "journal", got, {"op": "equals", "arg": want}, shots,
                   derive={"delivery": {"body_sha256": sha}})
        return got

    def draft(self, alias, expect_item_marker, name, must_contain=()):
        """The recipient's agent-drafted reply, decided by its human (`y` Approve)."""
        w = self.w
        tui = w.tuis[alias]
        w.reset_ui(alias)
        open_decision(tui, "Decision: Recipient draft", timeout=60)
        wait_inert(tui)
        assert "[y] Approve" in tui.get_screen_text(), tui.get_screen_text()
        shot = self.shot(alias, name + "-draft-frame")
        frame = compact(tui.get_screen_text())
        for needle in must_contain:
            assert needle in frame, f"draft frame lacks {needle!r}:\n{frame}"
        tui.send("y")
        return shot

    # ══ Boot ═══════════════════════════════════════════════════════════

    def boot(self):
        w, rec = self.w, self.rec
        rec.beat("boot", "Boot", "Configured peer misses boot discovery, starts later, is delivered to without restart")
        for alias in ROSTER:
            if alias not in ("marcus-arch", "lena-po"):
                w.start_daemon(alias)
        w.start_daemon("lena-po")
        failed = wait(lambda: [l for l in w.runtime_log("lena-po").splitlines()
                               if "AgentCard refresh failed" in l and "peer_id=marcus-arch" in l],
                      lambda: w.runtime_log("lena-po")[-3000:], 60)
        rec.w("boot", "lena-po", "first_discovery_failed", "runtime_log", len(failed) >= 1, {"op": "true"})
        marcus_posts_before = [r for r in w.hosts["marcus-arch"].requests() if r.get("method") == "POST"]
        rec.w("boot", "marcus-arch", "no_post_before_start", "http_ledger", len(marcus_posts_before), {"op": "count", "arg": 0})
        self.lena_pid = w.daemons["lena-po"].pid
        w.start_daemon("marcus-arch")
        recovered = wait(lambda: [l for l in w.runtime_log("lena-po").splitlines()
                                  if "A2aCatalogChanged" in l and "peer_id=marcus-arch" in l],
                         lambda: w.runtime_log("lena-po")[-3000:], 120)
        rec.w("boot", "lena-po", "catalog_recovered_after_failure", "runtime_log", len(recovered) >= 1, {"op": "true"})
        for alias in ROSTER:
            w.start_tui(alias)
        for alias in ROSTER:
            self.shot(alias, "attached-ready")
        w.command("lena-po", "/team status")
        tui = w.tuis["lena-po"]
        wait(lambda: "- marcus-arch" in tui.get_screen_text(), tui.get_screen_text, 60)
        local: list = []
        status = _chat_pages(tui, "lena-status", local)
        for label, screen in local:
            w.snapshots.append(("lena-po", label, screen))
        rec.w("boot", "lena-po", "status_lists_late_peer", "painted", compact(status),
              {"op": "contains", "arg": "- marcus-arch ("}, ["lena-po/lena-status-*"])

    def boot_verify(self):
        w, rec = self.w, self.rec
        marcus_item = self.items["act1-prose"]["marcus-arch"]
        arrivals = [e for e in w.events("marcus-arch", "recipient_item_received") if STORY_MARK in e["content"]]
        rec.w("boot", "marcus-arch", "scene_message_received_once", "journal", len(arrivals), {"op": "count", "arg": 1},
              derive=jc(STORY_MARK))
        posts = [r for r in w.hosts["marcus-arch"].requests()
                 if r.get("method") == "POST" and any(STORY_MARK in t for t in r.get("text_parts", []))]
        rec.w("boot", "marcus-arch", "scene_message_posted_once", "http_ledger", len(posts), {"op": "count", "arg": 1},
              derive={"ledger_posts": {"host": "marcus-arch", "text_sha256_of_scene_turn": ["lena-po", 0]}})
        rec.w("boot", "marcus-arch", "item", "journal", marcus_item, {"op": "equals", "arg": arrivals[0]["address"]["item"]})
        rec.w("boot", "lena-po", "sender_daemon_unchanged", "runtime_log",
              [w.daemons["lena-po"].pid == self.lena_pid, w.daemons["lena-po"].poll() is None,
               len(list(w.root.glob("lena-po.daemon-*.log")))], {"op": "equals", "arg": [True, True, 1]})
        send_action = w.events("lena-po", "team_send_action_recorded")[0]
        rec.w("boot", "lena-po", "sender_action_addressed_late_peer", "journal",
              [r["alias"] for r in send_action["recipients"]], {"op": "sorted_equals", "arg": [
                  "marcus-arch", "jun-dev", "aisha-dev", "tom-dev", "yuki-dev", "nina-ux", "sami-qa"]})

    # ══ Act 1 — Planning ═══════════════════════════════════════════════

    def act1(self):
        w, rec = self.w, self.rec
        rec.beat("act1-propose", "Act 1 · Planning", "Lena's agent proposes the sprint distribution; Lena approves exact recipients and content")
        rec.beat("act1-holders", "Act 1 · Planning", "Story holders are recorded on every addressed host (operator-typed: the proposal tool carries no holders)")
        rec.beat("act1-acks", "Act 1 · Planning", "Actual acknowledgements on the sender's action board; acceptance and auto replies are not inferred acknowledgements")
        recipients = ["marcus-arch", "jun-dev", "aisha-dev", "tom-dev", "yuki-dev", "nina-ux", "sami-qa"]
        turn = self.scripted("lena-po", 0)["content"][0]["input"]
        body = turn["body"]

        def nothing_delivered_yet():
            rec.negative("act1-propose", "lena-po", "no_remote_item_before_approval", "journal",
                         sum(len(w.received(a, STORY_MARK)) for a in recipients), {"op": "count", "arg": 0})
        sent = self.proposal("lena-po", "J10-L1-DISTRIBUTE", recipients, "story_assignment", body, "act1", nothing_delivered_yet)
        rec.w("act1-propose", "lena-po", "painted_proposal_exact_recipients", "painted", sent["frame_text"],
              {"op": "contains_all", "arg": ["To: " + ", ".join(recipients), "Type: story_assignment", "Nothing has been sent"]},
              [sent["frame"]])
        rec.w("act1-propose", "lena-po", "action_recipients_in_order", "journal",
              [r["alias"] for r in sent["action"]["recipients"]], {"op": "equals", "arg": recipients})
        items = {}
        for alias in recipients:
            event = w.await_arrival(alias, STORY_MARK)
            items[alias] = event["address"]["item"]
            rec.w("act1-propose", alias, "received_exact_body", "journal", event["content"], {"op": "equals", "arg": body})
            rec.w("act1-propose", alias, "authorship", "journal",
                  [event["authorship"], event["send_authorization"]], {"op": "equals", "arg": ["agent-composed", "human-decided"]})
        self.items["act1-prose"] = items
        self.settle("act1-propose", "lena-po", body, recipients, [sent["frame"]])
        for alias in recipients:
            self.shot(alias, "act1-arrival")
        # Aisha's and Tom's own policies react to the arrival: draft decided by her human, Tom's auto reply marked.
        self.draft("aisha-dev", STORY_MARK, "act1-aisha")
        wait(lambda: self.replies("aisha-dev", items["aisha-dev"]), w.tuis["aisha-dev"].get_screen_text, 45)
        # Holder record (operator-typed).
        w.command("lena-po", HOLDERS_SEND)
        holder_items = {}
        for alias in ("jun-dev", "tom-dev", "yuki-dev", "aisha-dev", "nina-ux", "sami-qa"):
            event = w.await_arrival(alias, HOLD_MARK)
            holder_items[alias] = event["address"]["item"]
            expected_list = [["PAY-7", "jun-dev"], ["PAY-8", "tom-dev"], ["PAY-9", "yuki-dev"],
                             ["PAY-10", "aisha-dev"], ["UX-3", "nina-ux"], ["QA-2", "sami-qa"]]
            full = story_rows(event, w.pins)
            want = [[k, "You" if a == alias else "Member", None if a == alias else a, None if a == alias else True]
                    for k, a in expected_list]
            rec.w("act1-holders", alias, "story_list_exact", "journal", full, {"op": "equals", "arg": want},
                  derive={"story_list": {"marker": HOLD_MARK}})
        self.items["act1-holders"] = holder_items
        self.settle("act1-holders", "lena-po", HOLDERS_SEND[HOLDERS_SEND.index(HOLD_MARK):],
                    ["jun-dev", "tom-dev", "yuki-dev", "aisha-dev", "nina-ux", "sami-qa"])
        self.draft("aisha-dev", HOLD_MARK, "act1-holders-aisha")
        rec.negative("act1-holders", "marcus-arch", "holder_record_not_sent_to_non_holder", "journal",
                     len(w.received("marcus-arch", HOLD_MARK)), {"op": "count", "arg": 0})
        # Acknowledgements: only the humans who press `a`.
        for alias in ("jun-dev", "nina-ux"):
            self.view(alias, items[alias], "act1-" + alias + "-view")
            w.tuis[alias].send("a")
            wait(lambda a=alias: any(e["address"]["item"] == items[a] if "address" in e else False
                                      for e in w.events(a, "recipient_item_acknowledged")),
                 w.tuis[alias].get_screen_text, 45)
            w.reset_ui(alias)
        self.view("jun-dev", holder_items["jun-dev"], "act1-jun-holder-view")
        w.tuis["jun-dev"].send("a")
        wait(lambda: any(e["address"]["item"] == holder_items["jun-dev"] for e in w.events("jun-dev", "recipient_item_acknowledged")),
             w.tuis["jun-dev"].get_screen_text, 45)
        w.reset_ui("jun-dev")
        action = sent["action"]["action"]
        board_text, bottom, shot = self.board("lena-po", f"/team board --action {action}", "Distribution board", "act1-board")
        rows = parse_board(board_text)
        rec.w("act1-acks", "lena-po", "board_acknowledged_exactly", "painted",
              sorted(a for a, r in rows.items() if r["peer_state"] == "acknowledged"),
              {"op": "sorted_equals", "arg": ["jun-dev", "nina-ux"]}, [shot], derive={"board": {"what": "acked"}})
        rec.negative("act1-acks", "lena-po", "board_does_not_infer_ack_from_replies", "painted",
                     sorted(a for a in ("tom-dev", "aisha-dev", "marcus-arch", "yuki-dev", "sami-qa")
                            if rows.get(a, {}).get("peer_state") == "acknowledged"),
                     {"op": "equals", "arg": []}, [shot], derive={"board": {"what": "inferred_acks"}})
        for alias in ("jun-dev", "nina-ux"):
            acks = [e for e in w.events(alias, "recipient_item_acknowledged") if e["address"]["item"] == items[alias]]
            rec.w("act1-acks", alias, "ack_in_own_journal", "journal", len(acks), {"op": "count", "arg": 1})
            rec.w("act1-acks", "lena-po", f"board_item_{alias}", "painted", rows[alias]["item"], {"op": "nonempty"}, [shot],
                  derive={"board": {"what": "item", "alias": alias, "must_equal_value": True}})
            rec.w("act1-acks", alias, "received_item", "journal", items[alias], {"op": "nonempty"})
            rec.same("act1-acks", ("lena-po", f"board_item_{alias}"), (alias, "received_item"), "board row is that host's item")
        rec.negative("act1-acks", "tom-dev", "auto_reply_is_not_an_acknowledgement", "journal",
                     len(w.events("tom-dev", "recipient_item_acknowledged")), {"op": "count", "arg": 0})
        tom_tui = w.tuis["tom-dev"]
        w.reset_ui("tom-dev")
        wait(lambda: "[auto-sent]" in tom_tui.get_screen_text() and
             f"/team view {holder_items['tom-dev']}" in compact(tom_tui.get_screen_text()), tom_tui.get_screen_text, 60)
        shot = self.shot("tom-dev", "act1-tom-auto-sent")
        rec.w("act1-acks", "tom-dev", "auto_sent_mark_painted", "painted", compact(tom_tui.get_screen_text()),
              {"op": "contains_all", "arg": ["[auto-sent]", "Received. Reviewing."]}, [shot])
        rec.w("act1-acks", "tom-dev", "auto_sent_mark_names_this_item", "painted",
              holder_items['tom-dev'] in viewed_ids(compact(tom_tui.get_screen_text())), {"op": "true"}, [shot],
              derive={"screen_has_item": {"marker": HOLD_MARK, "prefix": "/team view "}})
        self.act1_action = action

    # ══ Act 2 — Consultation ═══════════════════════════════════════════

    def act2(self):
        w, rec = self.w, self.rec
        for beat, title in (
            ("act2-consult", "Jun's agent proposes the question; Marcus receives only the approved message"),
            ("act2-busy", "Marcus defers (busy), reported to Jun as an expectation"),
            ("act2-reply", "Marcus's real reply reaches Jun"),
            ("act2-adr-edit", "Marcus's agent edits ADR-047 locally under the Write permission"),
            ("act2-adr-fanout", "The ADR notification is separately proposed, approved and received exactly"),
        ):
            rec.beat(beat, "Act 2 · Consultation", title)
        turn = self.scripted("jun-dev", 0)["content"][0]["input"]
        sent = self.proposal("jun-dev", "J10-J2-CONSULT", ["marcus-arch"], "consultation", turn["body"], "act2-consult")
        event = w.await_arrival("marcus-arch", CONSULT_MARK)
        consult = event["address"]["item"]
        self.items["act2-consult"] = {"marcus-arch": consult}
        rec.w("act2-consult", "marcus-arch", "received_exact_body", "journal", event["content"], {"op": "equals", "arg": turn["body"]})
        rec.w("act2-consult", "marcus-arch", "authorship", "journal", [event["authorship"], event["send_authorization"]],
              {"op": "equals", "arg": ["agent-composed", "human-decided"]})
        self.settle("act2-consult", "jun-dev", turn["body"], ["marcus-arch"])
        rec.w("act2-consult", "jun-dev", "action_single_recipient", "journal",
              [r["alias"] for r in sent["action"]["recipients"]], {"op": "equals", "arg": ["marcus-arch"]}, [sent["frame"]])
        for alias in ROSTER:
            if alias not in ("marcus-arch", "jun-dev"):
                rec.negative("act2-consult", alias, "consultation_not_disclosed", "journal",
                             len(w.received(alias, CONSULT_MARK)), {"op": "count", "arg": 0}, derive=jc(CONSULT_MARK))
        # Busy
        self.view("marcus-arch", consult, "act2-marcus-view")
        w.tuis["marcus-arch"].send("b")
        wait(lambda: self.replies("marcus-arch", consult), w.tuis["marcus-arch"].get_screen_text, 45)
        busy = self.replies("marcus-arch", consult)[-1]
        rec.w("act2-busy", "marcus-arch", "defer_recorded", "journal", [busy["kind"], busy["authorship"]],
              {"op": "equals", "arg": [{"type": "defer", "minutes": 30}, "human-written"]})
        w.reset_ui("marcus-arch")
        text, shot = self.thread("jun-dev", "marcus-arch", consult, "act2-jun-busy-pull")
        rec.w("act2-busy", "jun-dev", "busy_visible_as_reported_expectation", "thread_pull",
              "[defer30m—reportedexpectation]" in re.sub(r"[\s│]", "", text), {"op": "true"}, [shot])
        # Real reply
        w.reset_ui("jun-dev")
        w.reset_ui("marcus-arch")
        w.command("marcus-arch", f"/team reply {consult} {ANSWER}")
        wait(lambda: len(self.replies("marcus-arch", consult)) == 2, w.tuis["marcus-arch"].get_screen_text, 45)
        answer = self.replies("marcus-arch", consult)[-1]
        rec.w("act2-reply", "marcus-arch", "reply_human_written", "journal",
              [answer["content"], answer["authorship"], answer["send_authorization"]],
              {"op": "equals", "arg": [ANSWER, "human-written", "human-decided"]})
        text, shot = self.thread("jun-dev", "marcus-arch", consult, "act2-jun-answer-pull")
        rec.w("act2-reply", "jun-dev", "answer_visible_to_asker", "thread_pull", ANSWER[:40] in compact(text), {"op": "true"}, [shot])
        rec.w("act2-reply", "jun-dev", "thread_item", "thread_pull", thread_item(text, "marcus-arch"), {"op": "nonempty"}, [shot])
        rec.w("act2-reply", "marcus-arch", "received_item", "journal", consult, {"op": "nonempty"})
        rec.same("act2-reply", ("jun-dev", "thread_item"), ("marcus-arch", "received_item"), "same consultation item")
        # ADR edit
        adr_path = w.workspaces["marcus-arch"] / "ADR-047.md"
        before = sha256_path(adr_path)
        self.adr_before_text = adr_path.read_text().rstrip("\n")
        write_turn = self.scripted("marcus-arch", 0)["content"][0]["input"]
        tui = w.tuis["marcus-arch"]
        w.reset_ui("marcus-arch")
        w.command("marcus-arch", "J10-M2-ADR-EDIT")
        open_decision(tui, "Decision: Permission", timeout=60)
        wait_inert(tui)
        perm = self.shot("marcus-arch", "act2-write-permission")
        rec.w("act2-adr-edit", "marcus-arch", "permission_painted_before_write", "painted", compact(tui.get_screen_text()),
              {"op": "contains_all", "arg": ["Write", "file_path: ADR-047.md"]}, [perm])
        rec.negative("act2-adr-edit", "marcus-arch", "file_unchanged_before_approval", "file",
                     sha256_path(adr_path) == before, {"op": "true"}, [perm])
        tui.approve_permission()
        wait(lambda: adr_path.read_text() == write_turn["content"], lambda: adr_path.read_text(), 60)
        wait(lambda: len(w.turns("marcus-arch")) >= 2, lambda: w.stub.rows()[-3:], 60)
        rec.w("act2-adr-edit", "marcus-arch", "file_changed_by_write_tool", "file",
              [before != sha256_path(adr_path), adr_path.read_text() == write_turn["content"]],
              {"op": "equals", "arg": [True, True]})
        result_turn = w.turns("marcus-arch")[1]
        rec.w("act2-adr-edit", "marcus-arch", "tool_result_reported_to_model", "provider_log",
              [result_turn["tool_results"], "Successfully wrote" in result_turn.get("last_user", "")],
              {"op": "equals", "arg": [1, True]})
        self.adr_text = adr_path.read_text().rstrip("\n")
        # Fan-out
        fan = self.scripted("marcus-arch", 2)["content"][0]["input"]
        # The seeded fixture is the OLD decision; the notification body is only ever the file the Write tool produced.
        rec.negative("act2-adr-fanout", "marcus-arch", "seeded_fixture_was_not_the_final_document", "file",
                     self.adr_before_text == self.adr_text, {"op": "equals", "arg": False})
        sent = self.proposal("marcus-arch", "J10-M2-ADR-NOTIFY", ["lena-po", "jun-dev", "aisha-dev"], "architecture_update",
                             fan["body"], "act2-adr")
        adr_items = {}
        for alias in ("lena-po", "jun-dev", "aisha-dev"):
            event = w.await_arrival(alias, ADR_MARK)
            adr_items[alias] = event["address"]["item"]
            rec.w("act2-adr-fanout", alias, "received_exact_adr_text", "journal", event["content"],
                  {"op": "equals", "arg": self.adr_text})
            rec.w("act2-adr-fanout", alias, "authorship", "journal", [event["authorship"], event["send_authorization"]],
                  {"op": "equals", "arg": ["agent-composed", "human-decided"]})
        self.items["act2-adr"] = adr_items
        self.settle("act2-adr-fanout", "marcus-arch", fan["body"], ["lena-po", "jun-dev", "aisha-dev"])
        for alias in ROSTER:
            if alias not in adr_items and alias != "marcus-arch":
                rec.negative("act2-adr-fanout", alias, "adr_not_disclosed_to_unaddressed", "journal",
                             len(w.received(alias, ADR_MARK)), {"op": "count", "arg": 0}, derive=jc(ADR_MARK))
        rec.w("act2-adr-fanout", "marcus-arch", "separate_proposal_action", "journal",
              [r["alias"] for r in sent["action"]["recipients"]], {"op": "equals", "arg": ["lena-po", "jun-dev", "aisha-dev"]},
              [sent["frame"]])
        self.draft("aisha-dev", ADR_MARK, "act2-adr-aisha")
        wait(lambda: self.replies("aisha-dev", adr_items["aisha-dev"]), w.tuis["aisha-dev"].get_screen_text, 45)

    # ══ Act 3 — Design ═════════════════════════════════════════════════

    def act3(self):
        w, rec = self.w, self.rec
        rec.beat("act3-select", "Act 3 · Design", "Nina addresses the recorded payment-story holders only")
        rec.beat("act3-discrepancy", "Act 3 · Design", "Jun, holding both the ADR and the design, raises the discrepancy as a consultation Marcus receives")
        rec.beat("act3-carried-conflict", "Act 3 · Design", "The 19.21h conflict witness is consumed with its own provenance, never as current delivery")
        w.reset_ui("nina-ux")
        w.command("nina-ux", DESIGN_SEND)
        got = {}
        for alias in ("jun-dev", "tom-dev"):
            event = w.await_arrival(alias, DESIGN_MARK)
            got[alias] = event
            rec.w("act3-select", alias, "selected_for_own_story", "journal", event["selected_for"],
                  {"op": "equals", "arg": {"state": "Listed", "stories": ["PAY-7" if alias == "jun-dev" else "PAY-8"]}})
            rec.w("act3-select", alias, "sender_alias_attributed", "journal", event["alias"], {"op": "equals", "arg": "nina-ux"})
        self.items["act3-design"] = {a: e["address"]["item"] for a, e in got.items()}
        self.settle("act3-select", "nina-ux", DESIGN_SEND[DESIGN_SEND.index(DESIGN_MARK):], ["jun-dev", "tom-dev"])
        action = w.events("nina-ux", "team_send_action_recorded")[-1]
        rec.w("act3-select", "nina-ux", "addressed_exactly_holders", "journal",
              [r["alias"] for r in action["recipients"]], {"op": "equals", "arg": ["jun-dev", "tom-dev"]})
        for alias in ("lena-po", "marcus-arch", "aisha-dev", "yuki-dev", "sami-qa"):
            rec.negative("act3-select", alias, "non_holder_not_addressed", "journal",
                         len(w.received(alias, DESIGN_MARK)), {"op": "count", "arg": 0}, derive=jc(DESIGN_MARK))
        shot = self.draft("tom-dev", DESIGN_MARK, "act3-tom", ("nina-ux selected you for story PAY-8",))
        rec.w("act3-select", "tom-dev", "draft_frame_names_selection", "painted", compact(self.w.snapshots[-1][2]),
              {"op": "contains", "arg": "nina-ux selected you for story PAY-8"}, [shot])
        wait(lambda: self.replies("tom-dev", self.items["act3-design"]["tom-dev"]), w.tuis["tom-dev"].get_screen_text, 45)
        # Discrepancy at the receiving end: both documents are on Jun's host and they disagree.
        adr_event = w.received("jun-dev", ADR_MARK)[0]
        design_event = got["jun-dev"]
        rec.w("act3-discrepancy", "jun-dev", "adr_and_design_both_held", "journal",
              ["Persist received peer rows before publishing" in adr_event["content"],
               "show the card before the row is saved" in design_event["content"]],
              {"op": "equals", "arg": [True, True]})
        self.view("jun-dev", self.items["act3-design"]["jun-dev"], "act3-jun-design-view")
        w.reset_ui("jun-dev")
        turn = self.scripted("jun-dev", 2)["content"][0]["input"]
        sent = self.proposal("jun-dev", "J10-J3-CONFLICT", ["marcus-arch"], "consultation", turn["body"], "act3-conflict")
        event = w.await_arrival("marcus-arch", CONFLICT_MARK)
        self.settle("act3-discrepancy", "jun-dev", turn["body"], ["marcus-arch"])
        rec.w("act3-discrepancy", "marcus-arch", "consultation_received_exact", "journal", event["content"],
              {"op": "equals", "arg": turn["body"]})
        rec.w("act3-discrepancy", "marcus-arch", "authorship", "journal", [event["authorship"], event["send_authorization"]],
              {"op": "equals", "arg": ["agent-composed", "human-decided"]})
        self.view("marcus-arch", event["address"]["item"], "act3-marcus-conflict-view")
        w.reset_ui("marcus-arch")
        self.items["act3-conflict"] = {"marcus-arch": event["address"]["item"]}
        carried = self.carried_conflict()
        rec.w("act3-carried-conflict", "lena-po", "carried_identity_hashes", "file", carried, {"op": "nonempty"})
        rec.w("act3-carried-conflict", "lena-po", "carried_is_historical_not_current", "file",
              [carried["run"] != self.rec.run_id, carried["binary_sha256"] != sha256_path(self.w.binary)],
              {"op": "equals", "arg": [True, True]})

    def carried_conflict(self):
        root = Path(__file__).parent / "journeys/j10/receipts"
        found = sorted(root.glob("19-21b-80x24-*/identity.json"))
        assert len(found) == 1, f"the carried conflict witness must be exactly one committed receipt: {found}"
        identity = json.loads(found[0].read_text())
        return {"path": found[0].relative_to(Path(__file__).parent.parent).as_posix(),
                "sha256": sha256_path(found[0]), "run": identity["run"], "recorded_at": identity["recorded_at"],
                "binary_sha256": identity["daemon_binary_sha256"], "source_sha256": identity["source_sha256"],
                "scene_sha256": identity["scene_sha256"],
                "checkpoints_sha256": sha256_path(found[0].parent / "checkpoints.json"), "columns": identity["columns"], "rows": identity["rows"]}

    # ══ Act 4 — Status ═════════════════════════════════════════════════

    def act4(self):
        w, rec = self.w, self.rec
        rec.beat("act4-status", "Act 4 · Status", "Status requested from members with different disclosure levels")
        turn = self.scripted("lena-po", 2)["content"][0]["input"]
        sent = self.proposal("lena-po", "J10-L4-STATUS", turn["recipients"], "status_request", turn["body"], "act4")
        items = {}
        for alias in turn["recipients"]:
            event = w.await_arrival(alias, STATUS_MARK)
            items[alias] = event["address"]["item"]
            rec.w("act4-status", alias, "request_received_exact", "journal", event["content"], {"op": "equals", "arg": turn["body"]})
        self.items["act4-status"] = items
        self.settle("act4-status", "lena-po", turn["body"], turn["recipients"])
        for alias in ("marcus-arch", "tom-dev", "nina-ux", "sami-qa"):
            rec.negative("act4-status", alias, "unaddressed_member_not_asked", "journal",
                         len(w.received(alias, STATUS_MARK)), {"op": "count", "arg": 0}, derive=jc(STATUS_MARK))
        for alias in turn["recipients"]:
            self.view(alias, items[alias], "act4-" + alias + "-view")
            w.tuis[alias].send("s")
            wait(lambda a=alias: self.replies(a, items[a]), w.tuis[alias].get_screen_text, 45)
            w.reset_ui(alias)
        shared = {a: self.replies(a, items[a])[-1] for a in turn["recipients"]}
        rec.w("act4-status", "jun-dev", "status_level_shows_state", "journal", shared["jun-dev"]["status"],
              {"op": "equals", "arg": {"level": "status", "stories": [{"key": "PAY-7", "state": "acknowledged"}]}})
        rec.w("act4-status", "yuki-dev", "minimal_level_shows_story_only", "journal", shared["yuki-dev"]["status"],
              {"op": "equals", "arg": {"level": "minimal", "stories": [{"key": "PAY-9"}]}})
        rec.negative("act4-status", "yuki-dev", "withheld_state_field_absent", "journal",
                     json.dumps(shared["yuki-dev"]["status"]), {"op": "absent", "arg": "state"})
        rec.w("act4-status", "aisha-dev", "none_level_shares_nothing", "journal", shared["aisha-dev"]["status"],
              {"op": "equals", "arg": {"stories": []}})
        rec.w("act4-status", "aisha-dev", "none_level_reply_text", "journal", shared["aisha-dev"]["content"],
              {"op": "equals", "arg": "No status shared."})
        text, bottom, shot = self.board("lena-po", "/team board --last", "Distribution board · status_request",
                                        "act4-board")
        shot = shot.replace("-*", "-bottom")
        c = compact(bottom)
        rec.w("act4-status", "lena-po", "report_labels_each_member_source", "painted", c, {"op": "contains_all", "arg": [
            "jun-dev PAY-7 acknowledged", "Source: manually shared (jun-dev's policy: status)",
            "yuki-dev PAY-9 (limited detail — yuki-dev shares minimal)", "Source: manually shared (yuki-dev's policy: minimal)",
            "aisha-dev no status shared"]}, [shot])
        entry = c.split("yuki-dev PAY-9", 1)[1].split("aisha-dev no status", 1)[0]
        rec.negative("act4-status", "lena-po", "withheld_state_not_painted_in_minimal_members_entry", "painted", entry,
                     {"op": "absent_any", "arg": ["received", "acknowledged", "State", "state"]}, [shot],
                     derive={"member_entry": {"start": "yuki-dev PAY-9", "end": "aisha-dev no status"}})

    # ══ Act 5 — Handoff ════════════════════════════════════════════════

    def act5(self):
        w, rec = self.w, self.rec
        for beat, title in (
            ("act5-bug", "QA's agent proposes the bug report; Tom's host answers under his own policy"),
            ("act5-handoff", "Tom's human fix reply reaches QA, distinct from the automatic reply"),
            ("act5-retract", "QA retracts across hosts: the item is marked on Tom's host, never erased"),
        ):
            rec.beat(beat, "Act 5 · Handoff", title)
        turn = self.scripted("sami-qa", 0)["content"][0]["input"]
        self.proposal("sami-qa", "J10-S5-BUG", ["tom-dev"], "bug_report", turn["body"], "act5")
        event = w.await_arrival("tom-dev", BUG_MARK)
        bug = event["address"]["item"]
        self.items["act5-bug"] = {"tom-dev": bug}
        rec.w("act5-bug", "tom-dev", "received_exact", "journal", event["content"], {"op": "equals", "arg": turn["body"]})
        self.settle("act5-bug", "sami-qa", turn["body"], ["tom-dev"])
        tui = w.tuis["tom-dev"]
        wait(lambda: "[auto-sent]" in tui.get_screen_text() and f"/team view {bug}" in compact(tui.get_screen_text()),
             tui.get_screen_text, 60)
        shot = self.shot("tom-dev", "act5-tom-auto-sent")
        auto_text = compact(tui.get_screen_text())
        rec.w("act5-bug", "tom-dev", "recipient_sees_auto_sent_mark", "painted", auto_text,
              {"op": "contains_all", "arg": ["[auto-sent]", "Received. Reviewing."]}, [shot])
        rec.w("act5-bug", "tom-dev", "auto_sent_mark_names_this_item", "painted", bug in viewed_ids(auto_text),
              {"op": "true"}, [shot], derive={"screen_has_item": {"marker": BUG_MARK, "prefix": "/team view "}})
        rec.negative("act5-bug", "tom-dev", "auto_reply_is_not_a_human_fix", "journal",
                     len(self.replies("tom-dev", bug)), {"op": "count", "arg": 0})
        # Human fix
        w.reset_ui("tom-dev")
        w.command("tom-dev", f"/team reply {bug} {FIX}")
        wait(lambda: self.replies("tom-dev", bug), tui.get_screen_text, 45)
        fix = self.replies("tom-dev", bug)[-1]
        rec.w("act5-handoff", "tom-dev", "fix_human_written", "journal", [fix["content"], fix["authorship"], fix["send_authorization"]],
              {"op": "equals", "arg": [FIX, "human-written", "human-decided"]})
        text, shot = self.thread("sami-qa", "tom-dev", bug, "act5-sami-pull")
        rec.w("act5-handoff", "sami-qa", "fix_reaches_reporter", "thread_pull", FIX[:40] in compact(text), {"op": "true"}, [shot])
        rec.w("act5-handoff", "sami-qa", "thread_item", "thread_pull", thread_item(text, "tom-dev"), {"op": "nonempty"}, [shot])
        rec.w("act5-handoff", "tom-dev", "received_item", "journal", bug, {"op": "nonempty"})
        rec.same("act5-handoff", ("sami-qa", "thread_item"), ("tom-dev", "received_item"), "same bug item")
        # Retract from the sent thread
        sami = w.tuis["sami-qa"]
        sami.send("x")
        open_decision(sami, "Decision: Retract", timeout=60)
        wait_inert(sami)
        shot_c = self.shot("sami-qa", "act5-retract-confirm")
        rec.w("act5-retract", "sami-qa", "confirmation_says_marks_not_deletes", "painted",
              compact(sami.get_screen_text()), {"op": "contains_all", "arg": ["It does not delete it", "there is no un-retract"]}, [shot_c])
        sami.send("y")
        wait(lambda: w.events("tom-dev", "recipient_item_retracted"), sami.get_screen_text, 60)
        rec.w("act5-retract", "tom-dev", "item_marked_retracted", "journal",
              len(w.events("tom-dev", "recipient_item_retracted")), {"op": "count", "arg": 1})
        w.reset_ui("sami-qa")
        self.view("tom-dev", bug, "act5-tom-retracted-view")
        screen = compact(tui.get_screen_text())
        rec.w("act5-retract", "tom-dev", "marked_not_erased", "painted", screen,
              {"op": "contains_all", "arg": ["J10-BUG PAY-8: refund webhook retries twice on 504", "retract"]},
              ["tom-dev/act5-tom-retracted-view"])
        still = [e for e in w.events("tom-dev", "recipient_item_received") if e["address"]["item"] == bug]
        rec.w("act5-retract", "tom-dev", "original_still_journaled", "journal", len(still), {"op": "count", "arg": 1})
        w.reset_ui("tom-dev")

    # ══ Act 6 — Reprioritization ═══════════════════════════════════════

    def act6(self):
        w, rec = self.w, self.rec
        rec.beat("act6-reassign", "Act 6 · Reprioritization", "Urgent reassignment with an affected-party notice; accept and discuss against the same action")
        rec.beat("act6-defer", "Act 6 · Reprioritization", "A deferral reaches only its holder and is acknowledged by that holder")
        w.reset_ui("lena-po")
        w.command("lena-po", URGENT_SEND)
        got = {a: w.await_arrival(a, URGENT_MARK) for a in ("yuki-dev", "tom-dev")}
        items = {a: e["address"]["item"] for a, e in got.items()}
        self.items["act6-urgent"] = items
        self.settle("act6-reassign", "lena-po", URGENT_SEND[URGENT_SEND.index(URGENT_MARK):], ["yuki-dev", "tom-dev"])
        action = w.events("lena-po", "team_send_action_recorded")[-1]
        rec.w("act6-reassign", "lena-po", "one_action_addresses_new_and_affected_holder", "journal",
              [r["alias"] for r in action["recipients"]], {"op": "equals", "arg": ["yuki-dev", "tom-dev"]})
        rec.w("act6-reassign", "yuki-dev", "now_holds_story", "journal",
              [[s["key"], s["holder"]["kind"], s["holder"].get("alias"), s["holder"].get("peer")]
               for s in got["yuki-dev"]["stories"]["stories"]], {"op": "equals", "arg": [["PAY-8", "You", None, None]]})
        rec.w("act6-reassign", "tom-dev", "sees_new_holder", "journal",
              [[s["key"], s["holder"]["kind"], s["holder"].get("alias"), s["holder"].get("peer")]
               for s in got["tom-dev"]["stories"]["stories"]],
              {"op": "equals", "arg": [["PAY-8", "Member", "yuki-dev", peer_id_of(w.pins["yuki-dev"])]]})
        for alias in ("aisha-dev", "nina-ux", "marcus-arch", "sami-qa", "jun-dev"):
            rec.negative("act6-reassign", alias, "unaffected_member_not_notified", "journal",
                         len(w.received(alias, URGENT_MARK)), {"op": "count", "arg": 0}, derive=jc(URGENT_MARK))
        self.view("yuki-dev", items["yuki-dev"], "act6-yuki-view")
        w.tuis["yuki-dev"].send("y")
        wait(lambda: self.replies("yuki-dev", items["yuki-dev"]), w.tuis["yuki-dev"].get_screen_text, 45)
        accept = self.replies("yuki-dev", items["yuki-dev"])[-1]
        rec.w("act6-reassign", "yuki-dev", "accept_verdict", "journal", [accept["kind"], accept["content"], accept["authorship"]],
              {"op": "equals", "arg": [{"type": "accept"}, "Accepted.", "human-written"]})
        w.reset_ui("yuki-dev")
        self.view("tom-dev", items["tom-dev"], "act6-tom-view")
        w.tuis["tom-dev"].send("d")
        wait(lambda: "/team reply --discuss " + items["tom-dev"] in compact(w.tuis["tom-dev"].get_screen_text()),
             w.tuis["tom-dev"].get_screen_text, 30)
        w.tuis["tom-dev"].send("\x1b[200~" + CONCERN + "\x1b[201~")
        w.tuis["tom-dev"].send("\r")
        wait(lambda: self.replies("tom-dev", items["tom-dev"]), w.tuis["tom-dev"].get_screen_text, 45)
        discuss = self.replies("tom-dev", items["tom-dev"])[-1]
        rec.w("act6-reassign", "tom-dev", "discuss_verdict", "journal", [discuss["kind"], discuss["content"]],
              {"op": "equals", "arg": [{"type": "discuss"}, CONCERN]})
        w.reset_ui("tom-dev")
        text, bottom, shot = self.board("lena-po", f"/team board --action {action['action']}", "Distribution board", "act6-board")
        rows = parse_board(text)
        rec.w("act6-reassign", "lena-po", "board_counts_each_reply_on_same_action", "painted",
              {a: [rows[a]["item"], rows[a]["replies"]] for a in ("yuki-dev", "tom-dev")},
              {"op": "equals", "arg": {a: [items[a], 1] for a in ("yuki-dev", "tom-dev")}}, [shot],
              derive={"board": {"what": "replies", "must_equal_value": True}})
        for alias in ("yuki-dev", "tom-dev"):
            rec.w("act6-reassign", "lena-po", f"board_item_{alias}", "painted", rows[alias]["item"], {"op": "nonempty"}, [shot],
                  derive={"board": {"what": "item", "alias": alias, "must_equal_value": True}})
            rec.w("act6-reassign", alias, "received_item", "journal", items[alias], {"op": "nonempty"})
            rec.same("act6-reassign", ("lena-po", f"board_item_{alias}"), (alias, "received_item"), "board row is that host's item")
        for alias, needle in (("yuki-dev", "Accepted."), ("tom-dev", CONCERN[:30])):
            pulled, pshot = self.thread("lena-po", alias, items[alias], f"act6-lena-pull-{alias}")
            rec.w("act6-reassign", "lena-po", f"{alias}_verdict_visible_to_sender", "thread_pull", needle in compact(pulled),
                  {"op": "true"}, [pshot])
        # Deferral
        w.reset_ui("lena-po")
        w.command("lena-po", DEFER_SEND)
        dfr = w.await_arrival("jun-dev", DEFER_MARK)
        d_item = dfr["address"]["item"]
        self.settle("act6-defer", "lena-po", DEFER_SEND[DEFER_SEND.index(DEFER_MARK):], ["jun-dev"])
        rec.w("act6-defer", "jun-dev", "deferred_story_has_no_holder", "journal",
              [[s["key"], s["holder"]["kind"]] for s in dfr["stories"]["stories"]], {"op": "equals", "arg": [["PAY-7", "NoHolder"]]})
        for alias in ("yuki-dev", "tom-dev", "aisha-dev", "nina-ux", "marcus-arch", "sami-qa"):
            rec.negative("act6-defer", alias, "deferral_not_disclosed_to_others", "journal",
                         len(w.received(alias, DEFER_MARK)), {"op": "count", "arg": 0}, derive=jc(DEFER_MARK))
        self.view("jun-dev", d_item, "act6-jun-deferral-view")
        w.tuis["jun-dev"].send("a")
        wait(lambda: any(e["address"]["item"] == d_item for e in w.events("jun-dev", "recipient_item_acknowledged")),
             w.tuis["jun-dev"].get_screen_text, 45)
        rec.w("act6-defer", "jun-dev", "holder_acknowledged_deferral", "journal",
              len([e for e in w.events("jun-dev", "recipient_item_acknowledged") if e["address"]["item"] == d_item]),
              {"op": "count", "arg": 1})
        w.reset_ui("jun-dev")

    # ══ Act 7 — Policy ═════════════════════════════════════════════════

    def act7(self):
        w, rec = self.w, self.rec
        rec.beat("act7-policy", "Act 7 · Policy", "One interaction, distinct individual settings under a team floor")
        w.reset_ui("lena-po")
        w.command("lena-po", POLICY_SEND)
        items = {}
        resolved = {}
        for alias in ("jun-dev", "tom-dev", "aisha-dev"):
            event = w.await_arrival(alias, POLICY_MARK)
            items[alias] = event["address"]["item"]

            def joined(a=alias):
                return joined_policy({"recipient_item_received": w.events(a, "recipient_item_received"),
                                      "peer_interaction_surfaced": w.events(a, "peer_interaction_surfaced")}, POLICY_MARK)
            wait(lambda: joined(), lambda: "no policy decision joined to the delivered task", 45)
            resolved[alias] = joined()
        self.items["act7-policy"] = items
        self.settle("act7-policy", "lena-po", POLICY_SEND[POLICY_SEND.index(POLICY_MARK):], ["jun-dev", "tom-dev", "aisha-dev"])
        jp = {"joined_policy": {"marker": POLICY_MARK}}
        rec.w("act7-policy", "jun-dev", "stricter_individual_stays_wait", "journal", resolved["jun-dev"],
              {"op": "equals", "arg": [["notify-and-wait", "notify-and-wait", "notify-and-draft", "Individual"]]}, derive=jp)
        rec.w("act7-policy", "tom-dev", "loosening_does_not_defeat_floor", "journal", resolved["tom-dev"],
              {"op": "equals", "arg": [["notify-and-draft", "notify-and-auto", "notify-and-draft", "TeamCapped"]]}, derive=jp)
        rec.w("act7-policy", "aisha-dev", "draft_individual_matches_floor", "journal", resolved["aisha-dev"],
              {"op": "equals", "arg": [["notify-and-draft", "notify-and-draft", "notify-and-draft", "Individual"]]}, derive=jp)
        # Contrasting resolution at each host: Tom and Aisha get a drafted reply to approve, Jun a wait.
        tom_arrival_shot = self.shot("tom-dev", "act7-tom-arrival")
        tom_arrival = compact(w.tuis["tom-dev"].get_screen_text())
        for alias in ("tom-dev", "aisha-dev"):
            shot = self.draft(alias, POLICY_MARK, "act7-" + alias)
            wait(lambda a=alias: self.replies(a, items[a]), w.tuis[alias].get_screen_text, 45)
            reply = self.replies(alias, items[alias])[-1]
            rec.w("act7-policy", alias, "drafted_reply_human_decided", "journal",
                  [reply["authorship"], reply["send_authorization"]], {"op": "equals", "arg": ["agent-composed", "human-decided"]}, [shot])
        rec.negative("act7-policy", "jun-dev", "wait_host_produced_no_reply", "journal",
                     len(self.replies("jun-dev", items["jun-dev"])), {"op": "count", "arg": 0})
        shot = self.view("jun-dev", items["jun-dev"], "act7-jun-view")
        rec.w("act7-policy", "jun-dev", "waiting_for_human_painted", "painted", compact(w.tuis["jun-dev"].get_screen_text()),
              {"op": "contains", "arg": "[a] Acknowledge"}, [shot])
        w.reset_ui("jun-dev")
        rec.negative("act7-policy", "tom-dev", "no_auto_reply_to_this_item", "painted",
                     items["tom-dev"] in viewed_ids(tom_arrival), {"op": "equals", "arg": False}, [tom_arrival_shot],
                     derive={"screen_has_item": {"marker": POLICY_MARK, "prefix": "/team view "}})
        tom_files = {"individual": (w.workspaces["tom-dev"] / ".rustain/a2a-interaction.toml").read_text(),
                     "team": (w.workspaces["tom-dev"] / ".rustain/team-policy.toml").read_text()}
        rec.w("act7-policy", "tom-dev", "individual_file_asks_for_auto", "file", tom_files["individual"],
              {"op": "contains", "arg": 'response_mode = "notify-and-auto"'})
        rec.w("act7-policy", "tom-dev", "team_file_caps_design_update", "file", tom_files["team"],
              {"op": "contains", "arg": '[team.overrides.design_update]\nresponse_mode = "notify-and-draft"'})

    # ══ Resolution — retrospective ═════════════════════════════════════

    def resolution(self):
        w, rec = self.w, self.rec
        rec.beat("res-retro", "Resolution", "Retro request proposed and approved; share, redact and decline; aggregate only")
        turn = self.scripted("lena-po", 4)["content"][0]["input"]
        self.proposal("lena-po", "J10-L8-RETRO", turn["recipients"], "retro_request", turn["body"], "res")
        items = {}
        for alias in turn["recipients"]:
            event = w.await_arrival(alias, RETRO_MARK)
            items[alias] = event["address"]["item"]
        self.items["res-retro"] = items
        self.settle("res-retro", "lena-po", turn["body"], turn["recipients"])
        for alias in ("marcus-arch", "tom-dev", "aisha-dev"):
            rec.negative("res-retro", alias, "unaddressed_member_not_asked", "journal",
                         len(w.received(alias, RETRO_MARK)), {"op": "count", "arg": 0}, derive=jc(RETRO_MARK))
        shares = {}
        # Share
        for alias in ("jun-dev", "nina-ux"):
            self.view(alias, items[alias], f"res-{alias}-preview")
            w.tuis[alias].send("s")
            wait(lambda a=alias: self.replies(a, items[a]), w.tuis[alias].get_screen_text, 45)
            shares[alias] = self.replies(alias, items[alias])[-1]
            w.reset_ui(alias)
        # Redact: leave out reply times, then share the rest.
        self.view("yuki-dev", items["yuki-dev"], "res-yuki-preview")
        w.tuis["yuki-dev"].send("2")
        wait(lambda: "[2] reply times: left out" in compact(w.tuis["yuki-dev"].get_screen_text()),
             w.tuis["yuki-dev"].get_screen_text, 30)
        self.shot("yuki-dev", "res-yuki-redacted-preview")
        w.tuis["yuki-dev"].send("s")
        wait(lambda: self.replies("yuki-dev", items["yuki-dev"]), w.tuis["yuki-dev"].get_screen_text, 45)
        shares["yuki-dev"] = self.replies("yuki-dev", items["yuki-dev"])[-1]
        w.reset_ui("yuki-dev")
        # Decline
        self.view("sami-qa", items["sami-qa"], "res-sami-preview")
        w.tuis["sami-qa"].send("n")
        # The decline is a recorded, item-bound, human-decided retro reply with an empty contribution.
        wait(lambda: self.replies("sami-qa", items["sami-qa"]), w.tuis["sami-qa"].get_screen_text, 60)
        declined = self.replies("sami-qa", items["sami-qa"])
        rec.w("res-retro", "sami-qa", "decline_recorded_as_empty_human_decided_retro", "journal",
              [[r["kind"], r["send_authorization"], any(v for v in (r.get("retro") or {}).values())] for r in declined],
              {"op": "equals", "arg": [[{"type": "retro"}, "human-decided", False]]},
              derive={"item_replies": {"marker": RETRO_MARK, "fields": ["kind", "send_authorization", "retro_data"]}})
        w.reset_ui("sami-qa")
        for alias in ("jun-dev", "nina-ux", "yuki-dev"):
            rec.w("res-retro", alias, "shared_contribution_is_retro_kind", "journal",
                  [shares[alias]["kind"], shares[alias]["send_authorization"]], {"op": "equals", "arg": [{"type": "retro"}, "human-decided"]})
        rec.w("res-retro", "yuki-dev", "redaction_removes_field_on_the_wire", "journal",
              sorted(shares["yuki-dev"]["retro"]), {"op": "equals", "arg": ["received"]})
        rec.negative("res-retro", "yuki-dev", "withheld_reply_times_absent", "journal",
                     json.dumps(shares["yuki-dev"]["retro"]), {"op": "absent", "arg": "replyTimes"})
        rec.w("res-retro", "jun-dev", "full_share_has_reply_times", "journal", "replyTimes" in shares["jun-dev"]["retro"], {"op": "true"})
        # A decline is indistinguishable from nothing: whatever the product records carries no contribution data.
        carried = any(v for r in declined for v in (r.get("retro") or {}).values())
        rec.negative("res-retro", "sami-qa", "decline_shares_no_retro_contribution", "journal", carried, {"op": "equals", "arg": False})
        expected: dict[str, int] = {}
        for alias in ("jun-dev", "nina-ux", "yuki-dev"):
            for kind, count in shares[alias]["retro"]["received"].items():
                expected[kind] = expected.get(kind, 0) + count
        text, bottom, shot = self.board("lena-po", "/team board --last", "Retrospective report", "res-board")
        shot = shot.replace("-*", "-bottom")   # the report is read from the settled bottom screen
        c = compact(bottom)
        parsed = parse_retro_report(c)
        times = sorted(t for a in ("jun-dev", "nina-ux", "yuki-dev") for t in shares[a]["retro"].get("replyTimes", []))
        extra_fields = {k for a in ("jun-dev", "nina-ux", "yuki-dev") for k in shares[a]["retro"]} - {"received", "replyTimes", "ackTimes"}
        want_timing = None if not times else [retro_duration(times[(len(times) - 1) // 2]), len(times)]
        region = parsed["region"]
        live = retro_journals(w.events, ROSTER)
        _, retro_problems = retro_contributions(live, w.pins["lena-po"])
        assert not retro_problems, f"required retro replies missing or misbound: {retro_problems}"
        assert not extra_fields, f"unmodelled consented fields: {extra_fields}"
        rec.w("res-retro", "lena-po", "aggregate_received_counts_equal_consented", "painted", parsed["received"],
              {"op": "equals", "arg": retro_expected(live, "received", w.pins["lena-po"])}, [shot], derive={"retro_parse": "received", "against": "received"})
        rec.w("res-retro", "lena-po", "aggregate_reply_time_summary_equals_consented", "painted", parsed["timing"],
              {"op": "equals", "arg": retro_expected(live, "timing", w.pins["lena-po"])}, [shot], derive={"retro_parse": "timing", "against": "timing"})
        rec.w("res-retro", "lena-po", "aggregate_ack_time_summary_equals_consented", "painted", parsed["ack"],
              {"op": "equals", "arg": retro_expected(live, "ack", w.pins["lena-po"])}, [shot], derive={"retro_parse": "ack", "against": "ack"})
        rec.w("res-retro", "lena-po", "report_region_has_no_extra_fields", "painted", parsed["leftover"],
              {"op": "equals", "arg": RETRO_FOOTER}, [shot], derive={"retro_parse": "leftover"})
        for alias in ROSTER:
            rec.negative("res-retro", "lena-po", f"report_does_not_name_{alias}", "painted", region, {"op": "absent", "arg": alias}, [shot])

    # ══ Whole-run controls ═════════════════════════════════════════════

    def run_controls(self):
        w, rec = self.w, self.rec
        rec.beat("run-controls", "Verdict", "Scene-wide: no desync, only scripted turns consumed, no stray provider use")
        rows = w.stub.rows()
        rec.w("run-controls", "lena-po", "no_scene_desync", "provider_log", [r for r in rows if r.get("desync")], {"op": "equals", "arg": []})
        expected = {"lena-po": 6, "jun-dev": 4, "marcus-arch": 4, "aisha-dev": 4, "tom-dev": 2, "sami-qa": 2, "yuki-dev": 0, "nina-ux": 0}
        got = {a: len(w.turns(a)) for a in ROSTER}
        rec.w("run-controls", "lena-po", "provider_turns_exactly_the_scripted_ones", "provider_log", got, {"op": "equals", "arg": expected})
        for alias in ROSTER:
            rec.w("run-controls", alias, "daemon_alive_at_end", "runtime_log", w.daemons[alias].poll() is None, {"op": "true"})


# ══════════════════════════════════════════════════════════════════════
# Receipt: self-contained, sanitized, per-persona, indexed; and its checker.
# ══════════════════════════════════════════════════════════════════════

RECEIPT_ROOT = Path(__file__).parent / "journeys/j10/receipts"
REQUIREMENTS = Path(__file__).parent / "journeys/j10/scenes/19-26-j10-requirements.json"
VERDICT_TITLE = "the J10 scene capture"
VERDICT_POSTURE = ("eight personas on one host", "trusted-relay posture")
JOURNAL_EVENTS = (
    "recipient_item_received", "recipient_item_acknowledged", "recipient_item_replied",
    "recipient_item_retracted", "team_send_action_recorded", "team_send_recipient_settled",
    "peer_interaction_surfaced", "consent_granted",
)
UNSUPPORTED = (
    "Not eight people: one operator process drives eight isolated persona hosts on one machine; loopback with TLS and "
    "pinned identities, no WAN, no real network latency and no two-machine topology.",
    "Not the v1.0.0 binary and no build revision is claimed: the capture is identified by its binary digest; the checkout "
    "revision is recorded separately and a build revision appears only when attested. The tag is not relabelled.",
    "Agent proposals cannot carry story holders (the proposal tool has recipients, type and body only): the holder record, "
    "the holders-of selection and the reassignment are operator-typed sends, labelled as such.",
    "Model responses are deterministic scripted turns; they are never the witness. Witnesses are journals, team logs, painted "
    "screens, thread pulls, the HTTP ledger and the request log.",
    "Automatic replies are the product's fixed template, not inferred text; status and retro contents are the product's own "
    "host-fact projections, not authored prose.",
    "Trusted-relay crypto posture only: peer attribution is as strong as the credential scheme (fixture keys), not a human identity proof.",
    "No shared team memory, Jira/Confluence/Slack integration, WAN deployment, or unsupervised agent action is claimed.",
)


def sanitize(text: str, run: "RunIdentity") -> str:
    for needle, repl in ((str(run.root), "<run-root>"), (str(run.data_root), "<data-root>"), (str(Path.home()), "<home>")):
        text = text.replace(needle, repl)
    return text


class RunIdentity:
    def __init__(self, run_id, root, data_root, binary: Path, viewport, columns, rows_, scene: Path, sources: dict):
        self.run_id, self.root, self.data_root = run_id, root, data_root
        self.binary, self.viewport, self.columns, self.rows = binary, viewport, columns, rows_
        self.scene, self.sources = scene, sources


def binary_identity(binary: Path, client: Path | None = None) -> dict:
    repo = Path(__file__).resolve().parent.parent

    def git(*args):
        return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, timeout=30).stdout.strip()

    profile = "release" if "/release/" in str(binary) else "debug" if "/debug/" in str(binary) else "unknown"
    return {
        "sha256": sha256_path(binary), "bytes": binary.stat().st_size, "profile": profile,
        "daemon_sha256": sha256_path(binary), "client_sha256": sha256_path(client or binary),
        "client_is_daemon_binary": client is None or client == binary,
        "features": os.environ.get("RUSTAIN_J10_BINARY_FEATURES", "a2a").split(","),
        "checkout_revision": git("rev-parse", "HEAD"), "checkout_branch": git("rev-parse", "--abbrev-ref", "HEAD"),
        # The checkout is where the driver ran; the build is only as attested as the person who supplied it.
        "build_provenance": {"attested_revision": os.environ.get("RUSTAIN_J10_BINARY_REVISION"), "verified": False},
        "product_tree_dirty": bool(git("status", "--porcelain", "--", "src", "Cargo.toml", "Cargo.lock", "build.rs")),
        "release_tag_claim": False,
    }


def project_journal(world: World, alias: str, run: RunIdentity) -> dict:
    out = {}
    for name in JOURNAL_EVENTS:
        rows = [json.loads(sanitize(json.dumps(e), run)) for e in world.events(alias, name)]
        out[name] = rows
    return out



def pin_of(x: dict) -> dict:
    expect = x["expect"]
    dynamic = bool(re.search(r"ri_[A-Za-z0-9_-]{10,}|rustain-[0-9a-f]{6}|[0-9a-f]{40,}|capture-", json.dumps(expect.get("arg"))))
    dynamic = dynamic or bool((x.get("derive") or {}).get("against"))
    return {"persona": x["persona"], "key": x["key"], "kind": x["kind"],
            "expect": {"op": expect["op"]} if dynamic or "arg" not in expect else {"op": expect["op"], "arg": expect["arg"]},
            "derive": x.get("derive"), "screens": x.get("screens", [])}


def pinned_requirements(beats: dict, correlations: list, carried: dict) -> dict:
    return {
        "scene": SCENE_VERSION,
        "beats": {b: {"witnesses": sorted((pin_of(x) for x in v["witnesses"]), key=lambda d: (d["persona"], d["key"])),
                      "negatives": sorted((pin_of(x) for x in v["negatives"]), key=lambda d: (d["persona"], d["key"]))}
                  for b, v in beats.items()},
        "correlation_pairs": sorted([c["beat"], c["a"], c["b"]] for c in correlations),
        "carried": {"path": carried["path"], "sha256": carried["sha256"], "run": carried["run"],
                    "checkpoints_sha256": carried["checkpoints_sha256"]},
    }


def publish_receipt(world: World, rec: Recorder, scene: Scene, run: RunIdentity, binary_info: dict,
                    out_root: Path = RECEIPT_ROOT) -> Path:
    out = out_root / f"19-26-{run.viewport}-{run.run_id}"
    out.mkdir(parents=True, exist_ok=False)
    if not REQUIREMENTS.exists() and os.environ.get("RUSTAIN_J10_BOOTSTRAP_REQUIREMENTS") == "1":
        # First capture only: the requirement table is reviewed and committed, then never regenerated by a run.
        REQUIREMENTS.write_text(json.dumps(pinned_requirements(rec.beats, rec.correlations, scene.carried_conflict()),
                                           indent=2) + "\n")
    scene_sha = sha256_path(run.scene)
    personas: dict[str, dict] = {}
    screens_by_alias: dict[str, dict[str, str]] = {a: {} for a in ROSTER}
    for alias, name, screen in world.snapshots:
        relative = f"screens/{alias}/{name}.screen.txt"
        path = out / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(clean_screen(sanitize(screen, run)) + "\n")
        screens_by_alias[alias][name] = relative
    identity = {
        "run_id": run.run_id, "viewport": run.viewport, "columns": run.columns, "rows": run.rows,
        "binary_sha256": binary_info["sha256"], "scene_sha256": scene_sha,
        "driver_sha256": run.sources, "scene": SCENE_VERSION,
    }
    (out / "personas").mkdir()
    for alias in ROSTER:
        beats = {}
        for beat_id, beat in rec.beats.items():
            mine = {"witnesses": [x for x in beat["witnesses"] if x["persona"] == alias],
                    "negatives": [x for x in beat["negatives"] if x["persona"] == alias]}
            if mine["witnesses"] or mine["negatives"]:
                beats[beat_id] = json.loads(sanitize(json.dumps(mine), run))
        team_log = world.team_log(alias)
        document = {
            "identity": {**identity, "alias": alias, "role": ROLES[alias], "peer_pin": world.pins[alias],
                         "daemon_generations": len(list(world.root.glob(f"{alias}.daemon-*.log")))},
            "beats": beats,
            "journal": project_journal(world, alias, run),
            "team_log": json.loads(sanitize(json.dumps({k: v for k, v in team_log.items() if k != "export_path"}), run)),
            "provider_turns": [json.loads(sanitize(json.dumps({k: v for k, v in r.items()
                                                               if k in ("turn", "tool_names", "tool_results", "last_user", "desync", "stream")}), run))
                               for r in world.turns(alias)],
            "screens": screens_by_alias[alias],
        }
        text = json.dumps(document, indent=2, ensure_ascii=False) + "\n"
        (out / "personas" / f"{alias}.json").write_text(text)
        personas[alias] = {"file": f"personas/{alias}.json", "sha256": sha256_bytes(text.encode()),
                           "role": ROLES[alias], "screens": len(screens_by_alias[alias])}
    requirements = {b: sorted({(x["persona"], x["key"]) for x in v["witnesses"]}) for b, v in rec.beats.items()}
    negatives = {b: sorted({(x["persona"], x["key"]) for x in v["negatives"]}) for b, v in rec.beats.items()}
    pinned = pinned_requirements(rec.beats, rec.correlations, scene.carried_conflict())
    http = {a: [{k: v for k, v in r.items() if k != "text_parts"} for r in world.hosts[a].requests()] for a in ROSTER}
    (out / "http-ledger.json").write_text(json.dumps(http, indent=1) + "\n")
    index = {
        "story": "19-26-j10-scene-capture", "title": VERDICT_TITLE, "run_id": run.run_id,
        "viewport": run.viewport, "columns": run.columns, "rows": run.rows,
        "binary": binary_info, "driver": run.sources,
        "scene": {"name": SCENE_VERSION, "path": "tests_tui/journeys/j10/scenes/19-26-j10-v1.json", "sha256": scene_sha},
        "requirements_sha256": sha256_path(REQUIREMENTS) if REQUIREMENTS.exists() else None,
        "personas": personas,
        "acts": [{"act": act, "beats": [b for b, v in rec.beats.items() if v["act"] == act]}
                 for act in dict.fromkeys(v["act"] for v in rec.beats.values())],
        "beats": {b: {"act": v["act"], "title": v["title"],
                      "witnesses": [list(x) for x in requirements[b]], "negatives": [list(x) for x in negatives[b]]}
                  for b, v in rec.beats.items()},
        "correlations": rec.correlations,
        "carried_witnesses": {"conflict": scene.carried_conflict()},
        "http_ledger": {"file": "http-ledger.json", "sha256": sha256_path(out / "http-ledger.json")},
        "items_by_beat": scene.items,
        "verdict": {
            "title": VERDICT_TITLE,
            "statement": f"{VERDICT_TITLE}: eight personas on one host, trusted-relay posture, run {run.run_id} at {run.viewport}. "
                         "Every beat below is witnessed by product surfaces; scripted dialogue is never the witness.",
            "complete": True, "unsupported": list(UNSUPPORTED),
        },
    }
    text = json.dumps(index, indent=2, ensure_ascii=False) + "\n"
    (out / "index.json").write_text(text)
    problems = check_receipt(out)
    assert not problems, "the capture's own checker rejects it:\n" + "\n".join(problems)
    return out


def _load(path: Path):
    return json.loads(path.read_text(encoding="utf-8"))


def check_receipt(directory: Path) -> list[str]:
    """Return one line per defect, each naming its beat; an empty list is a passing scene verdict."""
    directory = Path(directory)
    problems: list[str] = []

    def fail(beat, message):
        problems.append(f"FAIL {beat}: {message}")

    try:
        index = _load(directory / "index.json")
    except (OSError, ValueError) as error:
        return [f"FAIL index: unreadable ({error})"]
    run_id = index.get("run_id")
    required = {}
    if REQUIREMENTS.exists():
        required = _load(REQUIREMENTS)
        if index.get("requirements_sha256") != sha256_path(REQUIREMENTS):
            fail("index", "requirements table differs from the one the capture ran under")
    else:
        fail("index", "the scene requirements table is missing")
    # Forbidden content anywhere in the retained tree.
    for path in sorted(directory.rglob("*")):
        if path.is_file():
            text = path.read_text(errors="replace")
            for pattern in FORBIDDEN_IN_RECEIPT:
                if pattern.search(text):
                    fail("sanitize", f"{path.relative_to(directory)} matches {pattern.pattern}")
    persona_docs = {}
    for alias in ROSTER:
        entry = index.get("personas", {}).get(alias)
        if entry is None:
            fail("persona:" + alias, "no per-persona receipt is indexed")
            continue
        path = directory / entry["file"]
        if not path.is_file():
            fail("persona:" + alias, "per-persona receipt file is missing")
            continue
        if sha256_path(path) != entry["sha256"]:
            fail("persona:" + alias, "per-persona receipt differs from its indexed digest")
            continue
        document = _load(path)
        persona_docs[alias] = document
        ident = document.get("identity", {})
        for field, expected in (("run_id", run_id), ("viewport", index.get("viewport")),
                                ("binary_sha256", index.get("binary", {}).get("sha256")),
                                ("scene_sha256", index.get("scene", {}).get("sha256")),
                                ("driver_sha256", index.get("driver")), ("alias", alias)):
            if ident.get(field) != expected:
                fail("persona:" + alias, f"identity {field} {ident.get(field)!r} does not match the index {expected!r}")
        for name, relative in document.get("screens", {}).items():
            shot = directory / relative
            if not shot.is_file() or not shot.read_text().strip():
                fail("persona:" + alias, f"screen {name} is missing or empty")
    # The wire ledger is a retained artifact: present, digest-checked, and the source of every POST claim.
    ledger = {}
    ledger_entry = index.get("http_ledger", {})
    ledger_path = directory / ledger_entry.get("file", "http-ledger.json")
    if not ledger_path.is_file():
        fail("boot", "http-ledger.json is missing")
    elif sha256_path(ledger_path) != ledger_entry.get("sha256"):
        fail("boot", "http-ledger.json differs from its indexed digest")
    else:
        ledger = _load(ledger_path)
    journals = {a: d.get("journal", {}) for a, d in persona_docs.items()}
    scene_doc = _load(SCENE)

    def expand(screen):
        alias, _, name = screen.partition("/")
        names = persona_docs.get(alias, {}).get("screens", {})
        return [(alias, n) for n in names if fnmatch.fnmatchcase(n, name)] if "*" in name else (
            [(alias, name)] if name in names else [])

    def screens_text(found):
        texts = []
        for screen in found.get("screens", []):
            for alias, name in expand(screen):
                relative = persona_docs[alias]["screens"][name]
                if (directory / relative).is_file():
                    texts.append((directory / relative).read_text())
        return compact("\n".join(texts))

    def screen_pages(found):
        return [(directory / persona_docs[a]["screens"][n]).read_text() for sc in found.get("screens", [])
                for a, n in expand(sc) if (directory / persona_docs[a]["screens"][n]).is_file()]

    def derived(pin, found, document):
        """Recompute the observation from retained artifacts; None when the pin names no derivation."""
        spec = pin.get("derive") or {}
        rows = document.get("journal", {}) if document else {}
        pins_by_alias = {a: d.get("identity", {}).get("peer_pin", "") for a, d in persona_docs.items()}
        if "screen_has_item" in spec:
            want = spec["screen_has_item"]
            item = next((e["address"]["item"] for e in rows.get("recipient_item_received", []) if want["marker"] in e.get("content", "")), None)
            return item is not None and item in viewed_ids(screens_text(found))
        if "story_list" in spec:
            event = next((e for e in rows.get("recipient_item_received", []) if spec["story_list"]["marker"] in e.get("content", "")), None)
            return story_rows(event, pins_by_alias) if event else None
        if "item_replies" in spec:
            want = spec["item_replies"]
            item = next((e["address"]["item"] for e in rows.get("recipient_item_received", []) if want["marker"] in e.get("content", "")), None)
            def field(r, f):
                return any(v for v in (r.get("retro") or {}).values()) if f == "retro_data" else r.get(f)
            return [[field(r, f) for f in want["fields"]] for r in rows.get("recipient_item_replied", []) if r.get("answers") == item]
        if "joined_policy" in spec:
            return joined_policy(rows, spec["joined_policy"]["marker"])
        if "board" in spec:
            parsed_rows = parse_board("\n".join(screen_pages(found)))
            what = spec["board"]["what"]
            if what == "acked":
                return sorted(a for a, r in parsed_rows.items() if r["peer_state"] == "acknowledged")
            if what == "inferred_acks":
                return sorted(a for a in ("tom-dev", "aisha-dev", "marcus-arch", "yuki-dev", "sami-qa")
                              if parsed_rows.get(a, {}).get("peer_state") == "acknowledged")
            if what == "item":
                return parsed_rows.get(spec["board"]["alias"], {}).get("item")
            if what == "replies":
                return {a: [parsed_rows.get(a, {}).get("item"), parsed_rows.get(a, {}).get("replies")] for a in ("yuki-dev", "tom-dev")}
        if "journal_count" in spec:
            want = spec["journal_count"]
            return sum(1 for e in rows.get(want["event"], []) if want["contains"] in e.get("content", ""))
        if "ledger_posts" in spec:
            want = spec["ledger_posts"]
            alias, nth = want["text_sha256_of_scene_turn"]
            body = scene_doc["personas"]["scene-" + alias]["turns"][nth]["content"][0]["input"]["body"]
            digest = sha256_bytes(body.encode())
            return sum(1 for r in ledger.get(want["host"], []) if r.get("method") == "POST" and digest in (r.get("text_sha256") or []))
        if "delivery" in spec:
            return footprint({a: j.get("recipient_item_received", []) for a, j in journals.items()}, ledger,
                             spec["delivery"]["body_sha256"])
        if "retro_parse" in spec:
            try:
                return parse_retro_report(screens_text(found))[spec["retro_parse"]]
            except IndexError:
                return None
        if "member_entry" in spec:
            want = spec["member_entry"]
            text = screens_text(found)
            try:
                return text.split(want["start"], 1)[1].split(want["end"], 1)[0]
            except IndexError:
                return None
        expect = pin["expect"]
        if pin["kind"] == "painted" and expect["op"] in ("contains", "contains_all", "absent") and "arg" in expect and found.get("screens"):
            return screens_text(found)
        if (pin["kind"] == "journal" and "exact" in pin["key"] and expect["op"] == "equals"
                and isinstance(expect.get("arg"), str)):
            return next((e["content"] for rows_ in rows.values() for e in rows_
                         if isinstance(e, dict) and e.get("content") == expect["arg"]), None)
        return "__none__"

    pinned_pairs = sorted(required.get("correlation_pairs", []))
    for beat_id, spec in required.get("beats", {}).items():
        have_product = False
        for bucket, label in (("witnesses", "witness"), ("negatives", "control")):
            for pin in spec.get(bucket, []):
                persona, key = pin["persona"], pin["key"]
                document = persona_docs.get(persona)
                found = None
                if document:
                    found = next((x for x in document.get("beats", {}).get(beat_id, {}).get(bucket, []) if x["key"] == key), None)
                if found is None:
                    fail(beat_id, f"required {label} {persona}/{key} is missing")
                    continue
                if found.get("run") != run_id:
                    fail(beat_id, f"{label} {persona}/{key} belongs to run {found.get('run')!r}, not {run_id!r}")
                    continue
                # Predicate, kind and derivation are the committed pins, never what the receipt says about itself.
                got_expect = found.get("expect", {})
                if (found.get("kind") != pin["kind"] or got_expect.get("op") != pin["expect"]["op"]
                        or ("arg" in pin["expect"] and got_expect.get("arg") != pin["expect"]["arg"])
                        or found.get("derive") != pin.get("derive") or found.get("screens", []) != pin.get("screens", [])):
                    fail(beat_id, f"{label} {persona}/{key} does not carry its pinned kind, predicate or derivation")
                    continue
                if pin["kind"] not in PRODUCT_KINDS:
                    fail(beat_id, f"{label} {persona}/{key} is {pin['kind']!r}, not a product-observed witness")
                    continue
                effective = {"op": pin["expect"]["op"], "arg": pin["expect"].get("arg", got_expect.get("arg"))}
                if not evaluate(effective, found.get("value")):
                    fail(beat_id, f"{label} {persona}/{key} observed {str(found.get('value'))[:80]!r}, which violates its expectation")
                    continue
                contains_family = pin["expect"]["op"] in ("contains", "contains_all", "absent") and "arg" in pin["expect"]
                if pin["kind"] == "painted" and not pin.get("screens"):
                    fail(beat_id, f"painted {label} {persona}/{key} names no designated screen")
                    continue
                if pin["kind"] == "painted" and pin["expect"]["op"] == "true" and not pin.get("derive"):
                    fail(beat_id, f"painted {label} {persona}/{key} is a bare assertion with no derivation")
                    continue
                artifact = derived(pin, found, document)
                if (pin.get("derive") or {}).get("board", {}).get("must_equal_value") and artifact != found.get("value"):
                    fail(beat_id, f"{label} {persona}/{key}: the retained board shows {str(artifact)[:60]!r}, not the recorded value")
                    continue
                if (pin.get("derive") or {}).get("against"):
                    retro_pin = persona_docs["lena-po"].get("identity", {}).get("peer_pin", "")
                    retro_rows = {a: d.get("journal", {}) for a, d in persona_docs.items()}
                    _, retro_problems = retro_contributions(retro_rows, retro_pin)
                    if retro_problems:
                        fail(beat_id, f"{label} {persona}/{key}: required retro reply missing or misbound: {'; '.join(retro_problems)}")
                        continue
                    recomputed = retro_expected(retro_rows, pin["derive"]["against"], retro_pin)
                    if artifact != recomputed or found.get("value") != recomputed:
                        fail(beat_id, f"{label} {persona}/{key}: the screen shows {str(artifact)[:60]!r}, the retained consented samples give {str(recomputed)[:60]!r}")
                        continue
                    have_product = have_product or bucket == "witnesses"
                    continue
                if artifact != "__none__" and not evaluate(effective, artifact):
                    fail(beat_id, f"{label} {persona}/{key}: the retained artifacts show {str(artifact)[:80]!r}, which violates its expectation")
                    continue
                for screen in found.get("screens", []):
                    if not expand(screen):
                        fail(beat_id, f"{label} {persona}/{key} cites screen {screen}, which is not retained")
                if bucket == "witnesses":
                    have_product = True
        if spec.get("witnesses") and not have_product:
            fail(beat_id, "no product-observed witness (solely scripted dialogue cannot carry a beat)")
    # Cross-host correlations: the exact distinct endpoint pairs, and agreement.
    pairs = sorted([c["beat"], c["a"], c["b"]] for c in index.get("correlations", []))
    if pairs != pinned_pairs:
        fail("index", "the cross-host correlation endpoint pairs differ from the pinned set")
    for item in index.get("correlations", []):
        if item["a"][0] == item["b"][0]:
            fail(item["beat"], "a correlation must join two different hosts")
        values = []
        for persona, key in (item["a"], item["b"]):
            found = next((x for x in persona_docs.get(persona, {}).get("beats", {}).get(item["beat"], {}).get("witnesses", [])
                          if x["key"] == key), None)
            values.append(found.get("value") if found else None)
        if values[0] is None or values[0] != values[1]:
            fail(item["beat"], f"{item['a']} and {item['b']} do not agree ({item['note']}): {values}")
    # Carried witness: pinned, hashed, internally consistent, historical.
    carried = index.get("carried_witnesses", {}).get("conflict")
    repo = Path(__file__).resolve().parent.parent
    pin_carried = required.get("carried", {})
    if not carried:
        fail("act3-carried-conflict", "the carried conflict witness is not recorded")
    else:
        path = repo / carried["path"]
        if (carried["path"], carried["sha256"], carried["run"], carried.get("checkpoints_sha256")) != (
                pin_carried.get("path"), pin_carried.get("sha256"), pin_carried.get("run"), pin_carried.get("checkpoints_sha256")):
            fail("act3-carried-conflict", "the carried witness is not the pinned historical receipt")
        if not path.is_file() or sha256_path(path) != carried["sha256"]:
            fail("act3-carried-conflict", "the carried conflict receipt is missing or its digest differs")
        else:
            identity = _load(path)
            if identity.get("run") != path.parent.name or identity.get("run") != carried["run"]:
                fail("act3-carried-conflict", "the carried identity does not match its declared run")
            for field in ("daemon_binary_sha256", "source_sha256", "scene_sha256", "recorded_at"):
                if identity.get(field) != carried.get({"daemon_binary_sha256": "binary_sha256"}.get(field, field)):
                    fail("act3-carried-conflict", f"carried field {field} differs from its declared identity")
            checkpoints = path.parent / "checkpoints.json"
            if not checkpoints.is_file() or sha256_path(checkpoints) != carried.get("checkpoints_sha256"):
                fail("act3-carried-conflict", "declared evidence checkpoints.json is missing or differs from its pinned digest")
        if carried["run"] == run_id or carried["binary_sha256"] == index.get("binary", {}).get("sha256"):
            fail("act3-carried-conflict", "a carried receipt is presented as this run's delivery")
    # Verdict wording and delimitation.
    verdict = index.get("verdict", {})
    statement = verdict.get("statement", "")
    for phrase in (VERDICT_TITLE, *VERDICT_POSTURE):
        if phrase not in statement:
            fail("verdict", f"verdict does not say {phrase!r}")
    if len(verdict.get("unsupported", [])) < len(UNSUPPORTED):
        fail("verdict", "unsupported PRD capabilities are not delimited")
    binary = index.get("binary", {})
    if "checkout_revision" not in binary or binary.get("build_provenance", {}).get("verified") is not False:
        fail("verdict", "checkout revision and (unverified) build provenance are not distinguished")
    for role in ("daemon", "client"):
        if len(binary.get(role + "_sha256", "")) != 64:
            fail("verdict", f"{role} binary digest is not recorded")
    if binary.get("release_tag_claim") is not False:
        fail("verdict", "the binary is relabelled as a release")
    if index.get("viewport") != "80x24":
        fail("verdict", "the canonical capture is 80x24")
    return problems


def requirements_from(directory: Path) -> dict:
    """Pin predicates, kinds and derivations from a reviewed receipt (a human reads the diff, then commits it)."""
    directory = Path(directory)
    index = _load(directory / "index.json")
    beats: dict = {}
    for alias in ROSTER:
        for beat_id, buckets in _load(directory / "personas" / f"{alias}.json")["beats"].items():
            slot = beats.setdefault(beat_id, {"witnesses": [], "negatives": []})
            slot["witnesses"] += buckets["witnesses"]
            slot["negatives"] += buckets["negatives"]
    return pinned_requirements(beats, index["correlations"], index["carried_witnesses"]["conflict"])


def main(argv=None) -> int:
    import argparse
    parser = argparse.ArgumentParser(description="Check a J10 scene capture receipt; nonzero names the failing beat.")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("check").add_argument("receipt", type=Path)
    sub.add_parser("requirements").add_argument("receipt", type=Path)
    args = parser.parse_args(argv)
    if args.cmd == "requirements":
        print(json.dumps(requirements_from(args.receipt), indent=2))
        return 0
    problems = check_receipt(args.receipt)
    for line in problems:
        print(line)
    print("PASS the J10 scene capture" if not problems else f"REJECT: {len(problems)} defect(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
