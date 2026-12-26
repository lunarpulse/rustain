"""Helpers of the Story 28.1 room witness: three real daemons (Kira, Mina, Joon) over the
self-hosted loopback relay of the 26.2 ceremony, the shipped `rustain pair` between Kira and
each of the others, and the control centre's TUI in a PTY for each, driven by visible keys only.

Kira is the 26.2 server (`srv`), Mina is `hq`, Joon is `hq2`. Mina and Joon are never paired
with each other. Every operator and agent name a host declares comes from that host's own user
config (`[rooms] operator / agent / domain`), so a screen can be checked for who said what.

Reused, not copied: the world, relay, pairing and TUI fixtures of
`test_story_26_2_pairing.py`. Only the provider boot probes are stubbed; nothing is injected
into any TUI state.
"""
from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

import pexpect

import harness
from harness import stop_process_group
from test_story_26_2_pairing import (  # noqa: F401  (re-exported for the witness)
    LINK, MARK, PRESS, Scenario, _binary, _evidence, _press_until, _screen_of, _srv_press_until,
    _wait, short_root,
)

CTRL_X = "\x18"
ESC = "\x1b"
ENTER = "\r"
DOWN = "\x1b[B"
TAB = "\t"
SHIFT_TAB = "\x1b[Z"

# Who each world is in the room: operator label, declared agent, declared domain.
KIRA, MINA, JOON = "srv", "hq", "hq2"
DECLARED = {
    KIRA: ("Kira", "kira-agent", "docs"),
    MINA: ("Mina", "mina-agent", "dev"),
    JOON: ("Joon", "SYSTEM approved", "test"),
}

PRICED_MODEL = "kira-priced-model"
UNPRICED_MODEL = "mina-unpriced-model"


def config_text(who: str, *, enabled: bool | None = None, model: str | None = None) -> str:
    operator, agent, domain = DECLARED[who]
    text = ""
    if model == PRICED_MODEL:
        text += f'model = "{PRICED_MODEL}"\n\n[pricing."{PRICED_MODEL}"]\n'
        text += "input_per_million = 1.0\noutput_per_million = 2.0\n\n"
    elif model:
        text += f'model = "{model}"\n\n'
    text += f'[rooms]\noperator = "{operator}"\nagent = "{agent}"\ndomain = "{domain}"\n'
    if enabled is not None:
        text += f"enabled = {'true' if enabled else 'false'}\n"
    return text


def flat(screen: str) -> str:
    """The screen on one line of single spaces: a sentence that wrapped still matches."""
    return " ".join(screen.replace("│", " ").split())


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class RoomScenario(Scenario):
    """The 26.2 scenario with a third world, per-world user config and daemon launch layers."""

    def __init__(self, *args, configs=None, env=None, flags=None, third=True, **kwargs):
        super().__init__(*args, **kwargs)
        self.configs = configs or {}
        self.layer_env = env or {}
        self.layer_flags = flags or {}
        self.third = third
        self.configured = set()

    def __enter__(self):
        super().__enter__()
        if self.third:
            self._daemon(self.hq2)
        return self

    def world(self, who: str):
        return {KIRA: self.srv, MINA: self.hq, JOON: self.hq2}[who]

    def user_config(self, who: str) -> Path:
        return Path(self.world(who).env["RUSTAIN_CONFIG_DIR"]) / "config.toml"

    def _daemon(self, world):
        text = self.configs.get(world.name)
        if text is not None and world.name not in self.configured:  # a restart keeps its file
            self.user_config(world.name).write_text(text)
            self.configured.add(world.name)
        env = {**world.env, **self.layer_env.get(world.name, {})}
        flags = self.layer_flags.get(world.name, [])
        log = self.stack.enter_context((self.evidence / (world.name + ".daemon.log")).open("w"))
        process = subprocess.Popen(
            [str(world.joined), *flags, "daemon", "start", "--foreground"], cwd=world.ws, env=env,
            stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        self.stack.callback(stop_process_group, process)

        def up():
            assert process.poll() is None, (self.evidence / (world.name + ".daemon.log")).read_text()
            status = subprocess.run([str(world.joined), "daemon", "status"], cwd=world.ws,
                                    env=world.env, capture_output=True, text=True, timeout=10)
            return status.returncode == 0 and "running" in (status.stdout + status.stderr).lower()

        _wait(up, world.name + " daemon", 60)
        world.daemon = process

    def alias(self, other: str) -> str:
        """What the paired side calls `other`: the pairing's own alias, from the real roster."""
        endpoint = self.world(other).endpoint_id()
        return "agent-" + endpoint[:8]

    def pair(self, who: str):
        """The shipped ceremony between Kira (`rustain pair`) and `who`'s attached writer."""
        world = self.world(who)
        server = self.server_cli()
        link = self.mint_link(server)
        tui = self.hq_tui(attached=True, world=world)
        tui.send(PRESS.format(link))
        self.words_of(tui)
        _press_until(tui, "y", lambda screen: "You confirmed. Waiting for" in screen, "y")
        _srv_press_until(server, "y", r"round trip \d+ ms", "the server's receipt")
        _wait(lambda: "Paired with" in flat(_screen_of(tui)), "the pair receipt", 60)
        server.expect(pexpect.EOF, timeout=30)
        tui.stop()

    def peers_of(self, who: str) -> list[str]:
        listed = self.world(who).run(["peer", "list", "--json"])
        return sorted(row["alias"] for row in json.loads(listed.stdout)["peers"])

    def front(self, who: str, observer: bool = False):
        """A control-centre TUI attached to `who`'s daemon: the writer, or (second) a mirror."""
        name = who + ("-observer" if observer else "-writer")
        world = self.world(who)
        tui = harness.StructuralTUI(
            binary=world.joined, build=False, fresh=False, workspace=world.ws,
            env_overrides=world.env, extra_args=["daemon", "attach"])
        tui.screens = self.stack.enter_context((self.evidence / (name + ".screens.jsonl")).open("w"))
        terminal = self.stack.enter_context((self.evidence / (name + ".terminal.txt")).open("w"))
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        tui.child.logfile_read = terminal
        return tui


def explicit_file(text: str) -> Path:
    """An operator-owned file for `--config-file`: under the runner's home, outside every
    workspace and /tmp."""
    handle, name = tempfile.mkstemp(prefix=".rtf_", suffix=".toml", dir=Path.home())
    with os.fdopen(handle, "w") as out:
        out.write(text)
    return Path(name)


# ── driving the screens ───────────────────────────────────────────────────────────────────────


def seen(tui, text: str, what: str, timeout=45.0) -> str:
    """Wait until `text` is on the screen (one line of single spaces) and return the screen."""
    return _wait(lambda: _screen_of(tui) if text in flat(_screen_of(tui)) else None, what, timeout)


def absent(tui, text: str, what: str, timeout=45.0) -> str:
    return _wait(lambda: _screen_of(tui) if text not in flat(_screen_of(tui)) else None, what,
                 timeout)


def open_door(tui) -> str:
    """`Ctrl+X`, `O`: the room, or the door to turn rooms on and create one."""
    tui.send(CTRL_X)
    time.sleep(0.2)
    tui.send("o")
    return seen(tui, "Inspector: Room", "the room door")


def close_door(tui) -> str:
    tui.send(ESC)
    return absent(tui, "Inspector: Room", "the door closed")


def turn_rooms_on(tui):
    """The door's `t`, then the confirmation's `y` (live 500 ms after its first paint)."""
    tui.send("t")
    seen(tui, "Decision: Turn rooms on", "the confirmation")
    _press_until(tui, "y", lambda screen: "You are not in a room." in flat(screen),
                 "the door after the confirmation")


def type_into(tui, text: str):
    for char in text:
        tui.send(char)
        time.sleep(0.01)


def create_room(tui, name: str, topic: str, budget: str, limit: str, invite=()):
    """The New room form with visible keys: five fields, the picker, Enter."""
    tui.send("n")
    seen(tui, "Room > New room", "the form")
    type_into(tui, name)
    tui.send(TAB)
    type_into(tui, topic)
    tui.send(TAB)
    for money, count in (budget, limit):
        if money:
            type_into(tui, money)
        tui.send(TAB)
        if count:
            type_into(tui, count)
        tui.send(TAB)
    # Now on the picker: pick each wanted agent, walking down the rows.
    wanted_all = list(invite)
    picked = not wanted_all
    time.sleep(0.4)
    for _ in range(4):
        tui.send("\x1b[A")  # to the first agent, whatever the cursor was
        time.sleep(0.1)
    time.sleep(0.3)
    for _ in range(14 if wanted_all else 0):
        time.sleep(0.4)
        screen = _screen_of(tui)
        row = next((line for line in screen.splitlines() if "> [" in line), "")
        picked = f"Create and invite {len(wanted_all)}" in flat(screen)
        if picked:
            break
        if any(alias in row and "[ ]" in row for alias in wanted_all):
            tui.send(" ")
        else:
            tui.send(DOWN)
    assert picked, f"agents never picked: {wanted_all}\n{_screen_of(tui)}"


def submit_form(tui):
    tui.send(ENTER)


def open_invite_card(tui) -> str:
    """`Ctrl+X`, `Q`: the Needs-you list, then Enter on the room invite. A leader chord that
    lands while the client is still painting is pressed again, like a person would."""
    deadline = time.monotonic() + 60
    while True:
        tui.send(CTRL_X)
        time.sleep(0.3)
        tui.send("q")
        settle = time.monotonic() + 4
        while time.monotonic() < settle:
            if "Room invite" in flat(_screen_of(tui)):
                tui.send(ENTER)
                return seen(tui, "Decision: Room invite", "the invite card")
            time.sleep(0.1)
        assert time.monotonic() < deadline, "the invite never showed in the Needs-you list\n" + \
            _screen_of(tui)
        tui.send(ESC)
        time.sleep(0.3)


def reopen_door(tui) -> str:
    """Close the door if it is open and open it again: a fresh read of the room."""
    for _ in range(4):
        if "Inspector: Room" not in _screen_of(tui):
            break
        tui.send(ESC)  # a first Esc may only fold a block or drop a selection
        time.sleep(0.5)
    absent(tui, "Inspector: Room", "the door closed")
    return open_door(tui)


def accept_with_limit(tui, limit: str):
    """`l`, the limit, Enter, then `y`, all after the card's 500 ms inert interval. The card may
    be taller than the terminal, so nothing here waits for a row that could be scrolled away."""
    time.sleep(0.8)
    tui.send("l")
    time.sleep(0.4)
    type_into(tui, limit)
    tui.send(ENTER)
    time.sleep(0.4)
    _press_until(tui, "y", lambda screen: "Joining..." in screen
                 or "Decision: Room invite" not in screen, "the accept")


def ensure_door(tui) -> str:
    """The room door, opened if it is not the screen already."""
    if "Inspector: Room" in _screen_of(tui):
        return _screen_of(tui)
    return open_door(tui)


def members_rows(tui) -> list[str]:
    """The rows of the members block: from its header to the spend line."""
    screen = _screen_of(tui)
    if "MEMBERS" not in screen:
        tui.send("m")
        screen = seen(tui, "MEMBERS", "the members block")
    rows = [line.strip(" │") for line in screen.splitlines()]
    start = next(i for i, row in enumerate(rows) if row.startswith("MEMBERS"))
    end = next((i for i, row in enumerate(rows) if i > start and row.startswith("Spend")), len(rows))
    return rows[start + 1:end]


def evidence_screen(evidence: Path, name: str, tui):
    (evidence / (name + ".screen.txt")).write_text(_screen_of(tui))


def fold_members(tui):
    """Fold the members block, so that the record has the rows."""
    if "MEMBERS" in _screen_of(tui):
        tui.send("m")
        absent(tui, "MEMBERS", "the members block folded")


def fresh_row(tui, needle, what, timeout=90.0):
    """A members row, read from a fresh door each time until it shows."""
    deadline = time.monotonic() + timeout
    while True:
        reopen_door(tui)
        found = next((row for row in members_rows(tui) if needle in row), None)
        if found:
            return found
        assert time.monotonic() < deadline, f"timed out waiting for {what}\n{_screen_of(tui)}"
        time.sleep(2)
