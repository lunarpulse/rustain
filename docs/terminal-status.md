# Terminal status (OSC 7501)

A terminal supervisor such as [herdr](https://herdr.dev) can tell when the foreground rustain session
needs you without reading its screen. The rich TUI (local, and `rustain daemon attach`) reports its
state to the terminal it runs in; the terminal decides what to show.

Reporting is **on by itself inside herdr** and **off everywhere else** unless you ask for it.

## Turning it on or off

| Environment | Result |
|---|---|
| `RUSTAIN_TERMINAL_STATUS=1` | On. |
| `HC_TERMINAL_ID` set and not empty (rustain is running in herdr), `RUSTAIN_TERMINAL_STATUS` unset or any value but `0` | On. |
| `RUSTAIN_TERMINAL_STATUS=0` | Off, even inside herdr. |
| Anything else (no `HC_TERMINAL_ID`, `RUSTAIN_TERMINAL_STATUS` unset or not `1`; an empty `HC_TERMINAL_ID`) | Off. |

The environment is read once, when the rich TUI starts. `NO_COLOR` does not affect it. Nothing is
read from a workspace or user config file, so a repository cannot switch it on.

Even when on, nothing is written unless stdout is a terminal that the rich TUI has set up: a pipe or
file, `rustain ask`, `rustain acp`, `rustain daemon attach --plain` and the daemon itself never emit it.

## What is written

One short sequence per **change** of state, between screen redraws, on the terminal's own output:

```
ESC ] 7501 ; state=<value> ESC \
```

The terminator is the two bytes `ESC \` (never BEL). There is no id, title, message, progress or
application field, so a frame can never carry a prompt, a command, an error text or a session id. The
values:

| Value | When |
|---|---|
| `state=idle` | The composer is ready. Reported at startup, and after a finished turn once you edit the composer. |
| `state=working` | A turn of this session is running (a tool call continuing the turn is still the same turn). |
| `state=blocked:kind=permission` | A tool call waits for your approval. |
| `state=blocked:kind=question` | The agent asked you a question. |
| `state=blocked:kind=auth` | A sign-in waits for you (a pasted key or code, or a browser or device login). |
| `state=done` | The turn finished successfully. It stays until you edit the composer or new work starts. |
| `state=error` | The turn stopped on a provider or turn failure. It stays until you edit the composer or a new turn starts. |
| `state=clear` | Written once when rustain leaves the terminal (normal exit, handled shutdown such as the first `SIGTERM`, or a panic). It removes the stale state. |

A blocked state wins while it waits, including after you set the prompt aside (`Esc`). A sign-in wait
comes first, then the oldest live permission or question of this session. An interruption (`Ctrl+C`)
returns to `idle`, never `done`. A subagent or peer that is running does not change the state of an
idle parent: the report describes the active session only.

A client attached to a daemon reports what it learns from the daemon: nothing until it knows the
session's state (it does not assume `idle` when it joins a turn already in flight), and a read-only
mirror never reports a reason, because it is told only how many approvals the writer owes. Detaching
clears only that terminal. Nothing is promised after `SIGKILL`, a lost terminal or an unhandled
process death, and under tmux or screen the sequence is not forwarded.

## Reading it back

With herdr's `hc` 0.1.23, start rustain through it and watch the terminal:

```sh
hc run --bg --name work -- rustain      # RUSTAIN_TERMINAL_STATUS need not be set
hc ls --table                           # STATUS: idle, working, blocked, done, error
hc get work --json                      # "status": {"state": "blocked", "kind": "permission"}
```

The list shows the state, not the blocked reason; `hc get` shows both.

To see the exact bytes without `hc`, record a session and look for the frames:

```sh
RUSTAIN_TERMINAL_STATUS=1 script -qc rustain /tmp/typescript
grep -a -o $'\e]7501;[^\e]*\e\\\\' /tmp/typescript | od -c | head
```

In a terminal that ignores OSC 7501 the sequence is consumed silently: no extra characters appear and
no cell moves.
