# Try it: two rustains and a relay on one machine

`rustain try` plays the control-centre scenes on your own machine: a control centre (**hq**) and a
server agent (**srv**) pair through a closed relay and talk to each other, with **recorded model
replies**. It needs no provider key, no account and none of your own configuration, keys or
history, and it never touches them. It is a Linux feature of a build with the `relay-server` and
`p2p` features; any other host or build says so before it makes anything.

A replay shows what the product does. It is **not a setup benchmark**: it is scripted, on one
machine, with nobody typing, so its times say nothing about how long first contact takes by
hand. To measure that, follow the pages by hand ([Live mode](#live-mode-the-by-hand-journey)).

## Replay

```
rustain try                  # every scene, in order
rustain try --scene 3        # scene 3, and the scenes it needs first, each once
```

The command needs a terminal (it refuses at once, with a sentence, when none of its standard
streams is one), prints how to watch each rustain and **waits until both windows are open**. Open
one terminal per window:

```
rustain try --hq
rustain try --srv
```

(`rustain try --pane NAME` is the same for any named terminal of the run; srv's `pair` terminal
is `--pane pair`.) A window is a read-only view of that rustain's real screen. Nothing you type in
it reaches the run, and closing or killing it does not end the run.

What you see in a window:

* **REPLAY** in the status row of both rustains for as long as they live. A decision the run
  makes for a rustain (the pairing votes, a permission, a consent) is marked the same way, and is
  judged by the rustain itself when it arrives: a decision for a card that changed, that was
  answered already or that is not on screen does nothing, and says so.
* The real pairing: the three words compared on both screens, two verified votes, the paired
  receipt, a real round trip through the relay.
* The real conversation: hq's model asks srv's agent a question through the paired relay, srv's
  agent reads a file in its own workspace, and hq continues with the fact srv returned.
* The notice (scene 4): srv's agent asks hq a question while hq's operator has a half-typed note.
  hq says it needs you, `Ctrl+X j` opens that ask, the answer goes back to srv once, and the note
  is still in hq's prompt (the scene then sends it, so the next scene starts with an empty
  prompt). It first denies the cleanup write scene 3 left waiting on srv, so it follows scene 3.
  The replay starts no child agent, so the scene shows no running worker.

What is recorded, and what is real, is also printed when the command starts. The recorded model
replies of each scene are on its page; the rest is real: two rustain daemons, the relay and its
admission, the pairing, the conversation tools and their permission cards, all on loopback.

When it ends the command prints **one line per scene** saying what it proved, and which
requests each side's model got. It exits `0` only if every scene held, and non-zero if a scene did
not (a step that did not happen in time, a model request the script did not expect, a rustain that
ended). Ctrl-C, a hangup, a failed scene and a killed window all end the run clean: every child,
socket and file the run made is stopped and removed. The line "this executable: N bytes" reports
the size of the binary against the 41,943,040-byte reference; it is a figure, not a gate.

### What the run keeps to itself

Everything lives in one directory, `rustain-try-<12 hex>`, inside `$XDG_RUNTIME_DIR` (or
`/run/user/<uid>`; there is no fallback to `/tmp`). If your host has no such directory the command
says so and asks you to set `XDG_RUNTIME_DIR`. Every actor has its own `HOME`, data and
configuration directory there. Every listener is on `127.0.0.1` with a port the system chose. The
rustains reach the run's own relay and the run's own scripted model on loopback and nothing else.
A run killed with `SIGKILL` leaves its `0700` directory (its name says whose it was) and its
children die with it; nothing cleans old runs up for you.

The run refuses to start as root, on a kernel older than Linux 5.11, and when descriptor 63 is
already open in your shell (`63<file`); it refuses a pack whose scenes call a tool that is not
known to start no process, because a child of such a tool is outside the run's teardown. The one
exception is hq's own foreground worker (`task` with exactly a `description` and a `prompt`, called
by hq's agent; scene 4): it runs inside hq's daemon, not as a process of its own, and it holds no
tool at all. It has no file tool (those go through the sandbox's own file helper, a process the
daemon starts) and no command tool, so it starts no process; the replay's worker answers with the
recorded reply. (The two agents' own `Read`, `Write` and `Edit` calls, which a scene may script,
still go through that helper; it starts inside the daemon's process group, ends with the daemon and
is checked by the run's teardown with every other process of the run.) The worker is asked for
by hq's writer and runs only after the writer allows the launch card, with a profile the run wrote
that gives it no tool (`leaf_tools = "none"`); the daemon holds the worker to that at
dispatch, so a request for any tool is refused there as well as in the check made before the
run starts. A named agent, a model or backend choice, a resumed, background, batched or isolated
task, or any other key on the call refuses the pack. Each refusal is said before anything is made.

## Live mode: the by-hand journey

```
rustain try --mode live                  # the pages, to follow by hand
rustain try --mode live < record.txt     # the pages, then the UX block for the record
```

Live mode starts nothing and spends nothing. You follow the pages on two hosts that each run
rustain, with the provider you chose on each; the replies are the provider's, neither rustain says
REPLAY, and there is no manual configuration edit, restart or pull: conversation is turned on at
the pairing itself: where the words are compared, answer `t` instead of `y` (type `t` on srv,
press `t` on hq). That records the consent in each host's private conversation directory when you
confirm (see "Conversation consent at pairing" in `docs/relay-pairing.md`), costs no extra action
because it replaces the `y`, and is also your answer for the peer's conversation messages: no
sender-consent card is raised for them. Tool permission cards and the card of a `peer ping` stay.
An observer writes one line for every thing a person does (a command, a daemon start, an attach,
a paste, a question, a confirmation, a consent, a retry; failed inputs and retries count), with a
monotonic time in seconds, tab separated:

```
action	<seconds>	hq|srv	command|start|attach|paste|question|confirmation|consent|retry|queued	worked|failed
asked	<THREAD/MESSAGE>
answered	<seconds>	<THREAD/MESSAGE>
```

Three kinds of line are reported apart from the counted actions (D-172): each side's first
successful `start` (the daemon start) and first successful `attach`, and every `queued` line, the
opening of a queued card (`Ctrl+X q`, then Enter; only ever `worked`, a failed opening is a
`retry`). A failed start or attach, and a repeated one, are counted like any action. Answering a
queued card is counted.

The block starts at the first line of either side, starts included, and stops at the first
`answered` line for HQ's own ask (an answer to anything else does not count). It prints both
limits, both counts, both start totals and both queued-card openings, and the result: **met**
when srv took at most three counted actions, hq at most four, and it took **under** 300 s (exactly
300 s is not met); **not met** naming each limit that was passed; **incomplete** when the
correlated answer was never seen.

## Adding a scene

A scene is a file: add `assets/try-it/control-centre/scenes/NN-slug.json` (see
`scene-v1.example.json`). `rustain try --scene NN` replays it after its prerequisites, and the
runner has no code for any scene by name. Two things a file cannot bring with it: a scene whose
model reads a file needs that file in `assets/try-it/control-centre/fixtures/srv/` and in the runner's fixture list, and a scene may call only tools known to start no process
(`converse_with_peer`, `Read`, `Write`, `Edit`) and hq's plain `task` above. A model turn may
carry `"hold": "<name>"`: the scripted provider claims it when its request arrives and sends it
only when an `overlap` step of the scene releases that name (or fails the run after 60 s). One
name is one claimed request. A `held` wait ends when that request has reached the provider, and
the scene's `overlap` of that name (hq only, after the `held` wait) ends when one frame of hq's
pane shows every one of its `texts`, each a different thing, while the turn is held and no
decision card is in front or queued; it then releases the turn and waits until the provider
took the release. An `answered` wait also needs exactly one reply to the ask, now and when the
scene ends. A `view_link` or `control_link` wait reads the
link srv's `/share` door shows (scenes 5 and 6); a scene moves it to hq with `transfer`, as it does
a pairing link. A scene may press `esc` (to close the door or a reader) but never a letter that
answers a card: a card is answered by a `decide` step.
