# Quality-check hooks (default off)

A hook is a fixed local quality check **you** register. Rustain runs it around a tool call
(`before_tool`, `after_tool`) or at the end of a turn (`on_stop`), and it can decide whether the turn counts as
complete. First use: a "the tests must pass" stop gate.

Nothing runs unless you register it. There is no bundled hook, no default, no discovery, and nothing a
workspace, a project layer, `RUSTAIN_CONFIG_DIR`, `--config-file`, an imported profile, an ACP client, the
model or a peer can add or change. A hook runs for a native `rustain ask` turn and for a **local interactive TUI
turn** (see "Surfaces"), for ACP `session/prompt` turns and for the daemon's attached operator turns.

## Register a check

The one place that can register a hook is `hooks.toml` in the platform per-user rustain directory:

| Platform | Path |
|---|---|
| Linux | `$XDG_CONFIG_HOME/rustain/hooks.toml`, else `~/.config/rustain/hooks.toml` |

`RUSTAIN_CONFIG_DIR` does **not** move it. A missing file means "no hooks"; so does a host with no per-user
configuration location at all (nothing could have been registered; a warning is logged). A file that is present but cannot be
proved trustworthy is an error that stops `ask` before any provider request (never "no hooks", and no other
source is tried): unreadable, a symbolic link or a symbolic link in the path (even one that resolves),
a dangling link, not owned by you, writable by group or others (use mode `0600`), larger than 16 KiB, not
UTF-8, malformed, or in a directory chain another user could replace entries in.

```toml
[on_stop]                                    # also: [before_tool], [after_tool]; at most one check per phase
command = "/usr/local/bin/rustain"           # absolute path; no PATH search, no shell
args = ["__hook-driver", "price-jq", "/usr/bin/jq"]   # fixed, literal arguments; no interpolation
read_paths = ["/usr"]                        # read-only (and execute) grants: the loader and libraries
result_protocol = "driver-v1"                # optional, see "Which result counts"
```

Rules, all checked when the file is loaded and again immediately before each run:

- `command` and every `read_paths` entry must be absolute, owned by you or root, not writable by group or
  others, with every directory above them owned by you or root and not writable by others. They are
  validated as objects (device and inode); the executable's SHA-256 is pinned and re-verified before exec.
- None of them may be inside the workspace or overlap rustain's configuration (platform and effective
  directories, every loaded trusted file), data or credential locations. A read grant that covers your home
  directory is therefore refused.
- A script is accepted only with its interpreter covered by `read_paths` (otherwise: "unsupported executable
  form"); register the native interpreter (`/usr/bin/sh` with `args = ["-c", "..."]`) instead.
- Unknown keys (`env`, `cwd`, ...) are rejected: a check has a fixed environment (`PATH=/usr/bin:/bin`,
  `LC_ALL=C`, `TMPDIR=<workspace>`), the workspace as its working directory and a closed standard input.
  One invalid entry rejects the whole file.

## How a check is confined

The check and everything it starts run under the enforcing sandbox, or not at all:

- Landlock ABI 6 (Linux 6.12+): reads only the executable, `read_paths`, the workspace and a few device
  files; writes only inside the designated workspace; no TCP; signals and abstract sockets scoped to its own
  tree. A seccomp filter also closes every socket, SysV/POSIX IPC, `io_uring`, `ptrace`, namespace and
  metadata-changing call, and `setsid`/`setpgid`.
- The workspace is the object the session's sandbox holds (not a path looked up again); it becomes the working
  directory by descriptor.
- No inherited descriptors, no inherited environment, no credentials.
- If the sandbox is off (`[sandbox] adapter = "noop"`), unavailable, below ABI 6, or the workspace overlaps
  rustain's configuration or credential locations, the check is **refused and not run**; `ask` reports why and
  exits non-zero (the TUI shows the refusal as the result of the call or of the turn's end). There is no fallback to
  an unconfined run.
- The check is the leader of its own process group. Whatever happens (exit, timeout, interrupt, dropped turn),
  the whole group is killed, the leader reaped and the output drained before the result is reported; interrupting
  `ask` waits for this before it exits. Time limit: the earlier of 30 seconds and the turn's `--max-duration`.

## Which result counts

| Registration | Result |
|---|---|
| plain command | exit `0` = passed; any other exit = *unclassified failure* (never repaired); a signal or time-out = failure |
| `result_protocol = "driver-v1"` | the trusted driver writes exactly one byte, `P` (exit 0) or `F` (exit 1), on a private pipe: pass or *failed assertion*. Anything else is a failure, never a pass |

`driver-v1` is available only for this rustain executable running the reviewed `price-jq` invocation above. It
is not a switch for an arbitrary interpreter, wrapper or project script.

For `ask`, a check that does not pass means the turn is **not** reported as completed: `ask` prints
`The end-of-turn check did not pass (<reason>)` and exits non-zero. Only a failed *assertion* of the trusted
driver can buy one repair (next section); every other non-pass is final.

## Worked example: the price transform

1. Install the driver: copy rustain to a private location you own, for example
   `install -m 0700 "$(command -v rustain)" /usr/local/bin/rustain` (as root, or into a `0700` directory of
   yours). A build output directory is group-writable and is rightly refused.
2. Project layout: a `price.jq` in the workspace root (the transform under test), e.g. `.price * .qty`.
3. Register (mode `0600`) the `on_stop` entry shown above in `~/.config/rustain/hooks.toml`. The runtime
   closure here is `/usr` (loader and libraries of `rustain` and `jq`); add `/lib` or `/lib64` if your system
   keeps them outside `/usr`.
4. Run `rustain ask "..."` in the project. The driver runs the trusted `jq` over the fixed input
   `{"price":3,"qty":2}` and compares the one number it prints with `6` *in its own code*. A working
   transform ends the turn normally. Change it to `.price + .qty` (result `5`) and the check fails its
   assertion. A `price.jq` that does not compile, prints anything but one number, or floods output is an
   infrastructure failure, not a failed test.

Missing requirements give an actionable refusal; no compiler, package registry or network is needed at
hook time. This setup is an example, not an executable allowlist.

## Phases and what they do

| Phase | When | Effect of a non-pass |
|---|---|---|
| `before_tool` | after policy and approval of a scheduler-managed tool call, before it runs | the call ends with one error result (`Blocked by the operator's before-tool check: ...`); no `Executing`, no invocation, no `after_tool` check |
| `after_tool` | once after a real, settled invocation (a tool-reported error counts; a cancelled call does not) | reported beside the result on stderr (`Hook: the after-tool check for <tool> did not pass: ...`); the tool result, its error, attachments and effects are never altered |
| `on_stop` | a genuine end of turn, after the response's usage was settled in the ledger | the turn is not reported as completed; a failed assertion may buy one repair |

- Approval and the check are independent: a declined or denied call runs no check, and a passing check never
  approves a call. `AskUserQuestion` and other protocol-only inputs have no check.
- A batch is run one call at a time only when it has an applicable `before_tool`/`after_tool` check; other batches keep
  their parallel fast path.
- A check is admitted only for a locally initiated interactive turn outside Plan mode (`--dry-run` is Plan mode),
  with no skill or agent tool restriction and no peer-derived material in the turn's context. That is checked
  again at the instant the check would start; if the mode changed while the `before_tool` check ran, the call
  does not run. An inapplicable turn simply runs without the check (not a refusal, not a pass).
- Handoffs (a tool-use stop), a response cut off by the token limit, a disconnect, a cancellation, a spent limit
  (`--max-turns`, `--max-duration`, `--max-cost`) and a failed usage-ledger append never run the stop check.

## Stop gate and one repair

When the trusted `driver-v1` driver reports a **failed assertion** at the end of a turn:

1. the response so far is folded into the session, followed by a separate user-role entry, labelled
   *Untrusted output of the operator's end-of-turn check*, holding the driver's bounded report (label, framing
   and both output streams together are at most 8 KiB). It is data for the model, not an instruction and not a
   grant;
2. the fold is saved to the session store; only after the save succeeds is exactly **one** more provider request
   made. A failed save, an interrupt, a deadline, or a change of Plan mode or other authority in the meantime
   means no further request and a non-success exit, and nothing partial is left in the stored session;
3. the request is charged like any other: `--max-turns`, `--max-cost`, the daily budget, accounting,
   `--max-duration` and cancellation all apply, and the tighter one wins;
4. the repaired end is checked again; if the assertion fails again the turn ends as not completed (no second
   repair). Reloading the session (`--session <id>`) reproduces exactly the messages that were sent.

A generic command, a driver that could not reach a verdict, a refused or cancelled check and a time-out are never
repaired.

## Interrupts and settlement

`ask` does not report an interruption (Ctrl-C), a deadline or the end of a turn until every check of that turn has
been stopped: the whole process group is killed, the leader reaped, output drained. If that cannot be proved the
turn fails with a message instead of reporting completion.

## Surfaces

| Surface | Runs checks | Notes |
|---|---|---|
| `rustain ask` | yes | as described above |
| the local TUI | yes, for turns you start in the TUI | see below |
| ACP agent (`rustain acp`) | yes, for `session/prompt` turns | `session/cancel` is the turn's cancellation: it stops a running check (whole process tree) before the prompt is answered `cancelled`. Reports use the existing `session/update` chunk types (a failed after-tool report and the repair notice as thought chunks; a non-pass of the end-of-turn check as the usual `Error:` message with stop reason `refusal`). The repair folds the response and the labelled report into the stored session before its one request. No new wire field. |
| the daemon | the attached writer's operator turns | repair once with the labelled report in the stored history, `InterruptTurn` stops a running check's tree before the terminal; a read-only attachment cannot start a turn so no check runs for it. Channel, cron, peer and A2A turns are unattended and run **no** check by construction (`attended` is set only for the operator turn); that is covered by the code path, not by a test that starts such a turn. Before/after-tool and Plan/taint/skill transitions have no daemon-specific witness (shared scheduler code, TUI witnesses). |

### The local TUI

The TUI reads `hooks.toml` again for **every turn you originate** (a file that was fine at start and is replaceable
now is refused now), and a turn with no registration is exactly the ordinary turn. The same loading, confinement,
admission and Plan-mode rules apply. In particular:

- A registration that cannot be proved (or a TUI session whose sandbox is off) does not silently disappear: the turn
  is refused before any provider request with an error notice (`... the turn was not started.`), exactly as `ask`
  refuses to start.
- A typed plan task's turn (plan execution) is automation inside a plan: no check runs there.
- `before_tool` that does not pass: the call ends with the error result shown in the tool block; nothing ran.
  `after_tool` that does not pass: an advisory notice (`Hook: the after-tool check for <tool> did not pass: ...`)
  appears beside the result; the turn keeps running and the result is untouched. A check that could not run
  (refused, cancelled, not admitted) is never shown as passed or as failed: it is a refusal, a cancellation or
  silence, never a green mark.
- `on_stop` that does not pass: an error notice (`The end-of-turn check did not pass (<reason>); the turn is not
  reported as completed.`) ends the turn; the partial answer stays in the transcript, retryable like any failed turn.
- A failed **assertion** of the trusted driver buys one repair: the TUI folds the response so far into the
  conversation, adds the check's labelled untrusted report as a separate `⤷` entry, saves the session, shows the
  notice `The end-of-turn check did not pass: asking the agent to repair it once ...` (notification log) and only then
  sends the one repair request; the agent's repair then streams into the transcript and is checked again. If the
  session cannot be saved there is no repair request and the turn ends as not completed.
- Ctrl-C (or any other way of interrupting the turn: quit, a tab change) stops the running check's whole process tree
  **before** the interruption is shown. An advisory notice says which check was stopped and that it counts as neither
  passed nor failed; a tree that cannot be proved gone is an error, never a quiet stop. Quitting waits (at most 15
  seconds) for the same proof.

## What is not covered yet

Hooks run for `ask` and the local TUI. ACP and the daemon never run a registered check (their behaviour is
unchanged), so they offer no repair or per-surface interrupt handling for it. Unattended turns (cron, channel, peer,
subagent) run no check by design.
