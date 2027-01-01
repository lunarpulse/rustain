# Running rustain as a supervised daemon

`rustain daemon` runs the agent headless for a single workspace. Story 12.1b adds
**service-manager supervision** (systemd / launchd auto-restart on crash, NFR50) and
a **crash post-mortem** record. This doc covers install, uninstall, and reading crash
state. (Unix only — Linux is P0, macOS P1; Windows is not supported, NFR33.)

> **Scope.** "Crash recovery" here means **detect the unclean exit → persist a
> post-mortem record → announce it on restart**. It does NOT replay conversations or
> re-run a missed flush — there is no message runtime until Story 12.2. Durability of
> your daily log is already guaranteed by Epic 11 / Story 12.0; the fresh daemon
> composes fresh memory that loads it.

## Paired conversation policy

The peer-transport daemon composes paired conversation only when the active
**user profile** opts in. It is off by default. Both hosts must enable it;
an operator pin alone is not a confirmed pairing. Workspace attempts to set
this policy are ignored with a notice, and an invalid profile policy disables
conversation rather than partially applying it.

```toml
[tools.config.conversation]
enabled = true
# Optional wake limits, each per 60 seconds (integers 1 through 10000):
peer_wakes = 5
session_wakes = 20

[tools.config.conversation.peers."<peer id>"]
accept = "hold"       # hold (default), allow, or refuse
can_interrupt = false # true: this peer's interrupt stops the exact running step first
agent_sends = false   # local agent's permission to send to this peer, default false
```

You do not have to write this by hand: answering the words of a pairing with `t` instead of `y`
records, in the daemon's private conversation directory, that your agent and that one peer may
talk, and it is also your answer for the peer's conversation messages (no sender-consent card; the
card of a `peer ping` and every tool permission card stay); see `docs/relay-pairing.md`,
"Conversation consent at pairing". A rule you write here for the same peer wins over it, and it
changes nothing for any other peer. `rustain team untrust <alias>` takes back the card skip.

Use the peer ID, not its alias, for the policy key. `allow` permits automatic
queueing. `can_interrupt = true` lets that paired peer's `interrupt` message stop
the step that was running when it arrived (it is independent of `accept`, and a
`refuse` rule never interrupts); a profile that sets it for any peer raises one fixed
notice saying so, told once to the attached writer and logged. A permitted peer can
interrupt again and again (at most the message limits allow), and the permission is read
once when the daemon composes: removing the key takes a restart, while `peer revoke` acts at
once. A permitted peer can also stop a turn that carries another peer's message. Without it an interrupt is refused as not permitted and the step
finishes. Expiry and revocation are checked again at the moment of cancelling (an interrupt that would expire before the cleanup can end is refused as expired and cancels nothing), and an
interrupt between local sessions is always refused. `hold` parks unsolicited
content for the writer; `refuse` refuses it. An unlisted peer defaults to hold
with no agent-send permission. Sender consent is enforced
separately; without an enforcing consent manager conversation is refused.
A local agent's `converse_with_peer` tool also needs `agent_sends` for its
target and ordinary tool permission; the operator's `peer send` does not need
that agent permission. What the agent sends is shown to the attached writer, and to
nobody else: one Stage line for the newest, `agent -> srv [steer] queued 3s`, one notice
when a send ends held, refused, expired, not sent, unknown or answered (once per state,
and none for what was already there when you attached). A send refused before an attempt
exists (the agent's tool call is turned away) shows no line; `/sessions` lists what you
sent, not what your agent sent. The read is body-free (peer alias, kind, mode, the receipt in words and its age) and keeps
only the newest eight sends in memory, so a daemon restart forgets the display (the
sender's record keeps the attempts). A read-only attachment and a stale writer are told
there is nothing to follow; a Peer-tier attachment is refused. Peer text is attributed,
untrusted content, not approval or permission.

When enabled, the attach protocol (version 21) has trusted-local current-writer frames to list
held messages and release or discard one. Decisions are tied to the listed
generation, and release rechecks pairing authority; stale, expired, revoked,
or otherwise invalid releases are refused. Read-only, non-writer and peer-tier
attachments cannot use these frames. The standalone and attached writer TUI
surfaces provide held-message decisions and a conversation read/compose view;
use `/talk <peer>` to open a peer conversation. The sender's
[CLI](p2p.md#paired-conversation) cannot release a held item.

The daemon keeps a private sender attempt record per workspace under the user
data directory (`conversation/<scope id>/`, where the scope is a random ID kept
in `conversation/scopes/`). If it cannot open the scope or that record safely,
conversation stays off; a record at the old `conversation/` path is not read.
Receipts report only observed milestones, not completion; after ambiguous
provider dispatch the sender can remain at its last confirmed milestone and
later become unknown.

## The load-bearing fact: supervisors run the **foreground** entrypoint

The generated unit/plist always invokes:

```
rustain --profile <profile> daemon start --foreground
```

`--foreground` runs the lifecycle loop in-process so the supervisor owns the daemon
directly. A bare `daemon start` re-execs and `setsid`-detaches a child, so the
launcher would exit immediately and the supervisor would restart-loop the launcher
instead of supervising the real daemon. The installer never generates a bare
`daemon start`.

## Install + enable

`rustain daemon install` detects your platform and renders the correct service file
(systemd unit on Linux, launchd plist on macOS). It embeds the **absolute** exe path,
the workspace (cwd), the active profile, and the user. The file name embeds a
workspace hash, so multiple workspaces install non-colliding services.

```sh
# Inspect what would be written (stdout only — no file written):
rustain daemon install --print

# Write it to the per-user location, then run the printed follow-up:
rustain daemon install
```

### Linux (systemd)

- **User scope (default, no root):** writes
  `~/.config/systemd/user/rustain-<hash>.service`, then run:

  ```sh
  systemctl --user daemon-reload && systemctl --user enable --now rustain-<hash>.service
  ```

- **System scope (`--system`, needs root):** writes
  `/etc/systemd/system/rustain-<hash>.service` with `User=<you>`, then run:

  ```sh
  sudo systemctl daemon-reload && sudo systemctl enable --now rustain-<hash>.service
  ```

The unit declares `Restart=on-failure` + `RestartSec=2` (restart on crash, **not** on
a clean `stop`) and a crash-loop guard (`StartLimitIntervalSec` / `StartLimitBurst`)
so a daemon that crashes immediately on boot does not spin forever.

### macOS (launchd)

Writes `~/Library/LaunchAgents/com.rustain.<hash>.plist`, then:

```sh
launchctl load ~/Library/LaunchAgents/com.rustain.<hash>.plist
```

`KeepAlive = { SuccessfulExit = false }` relaunches the daemon **only** on an unclean
exit, so a clean `stop` is honored. `RunAtLoad = true` starts it at load/login.

### Env pass-through

If `RUSTAIN_DATA_DIR` / `RUSTAIN_CONFIG_DIR` are set when you run `install`, they are
baked into the unit (`Environment=` / launchd `EnvironmentVariables`) so test/CI
overrides survive under supervision. Default installs omit them and rely on `$HOME`.

## Uninstall

```sh
rustain daemon uninstall            # matches the default --user scope
rustain daemon uninstall --system   # matches a --system install
```

`uninstall` first prints the disable/unload step you should run, then removes the
service file. It is **idempotent** — a second uninstall (file already gone) exits 0 as
a no-op. It touches **no** daemon runtime state (PID file / socket / crash records).

Disable/unload first:

```sh
# Linux user / system:
systemctl --user disable --now rustain-<hash>.service
sudo systemctl disable --now rustain-<hash>.service
# macOS:
launchctl unload ~/Library/LaunchAgents/com.rustain.<hash>.plist
```

## Session-boundary memory hooks (Story 12.1c)

The daemon fires a **`SessionBoundary`** on each of `daily_reset`, `idle_timeout`
(configurable), and graceful `Shutdown`. All three route through **one** code path
(`emit_session_boundary`) — never a parallel path — which, after finalizing the daily
log, drives three memory hooks:

- **`on_session_end` (recall).** The (optional) `RecallProviderPort` is invoked
  unconditionally at every boundary. The default is an explicit offline no-op
  (`NoopRecallProvider`); the headless daemon has no message runtime until attach
  (Story 12.2), so the transcript is **empty** (logged honestly — the emptiness comes
  from the missing source, not from the provider short-circuiting).

- **MEMORY.md file-edit auto-honor — hand-edit = consent, purged LIVE.** When you
  hand-delete a fact from `{workspace}/.rustain/MEMORY.md`, the daemon detects it on
  reload and **purges that fact from the search index immediately** — the deletion is
  the consent, so there is **no confirmation prompt**. The purge funnels through the
  exact same `RedactionRecord` + `refresh()` redaction sink that `/memory forget` uses
  (a content-stable token suppresses the fact across both the `MEMORY.md` copy and its
  daily-log re-derivation). "Never silent" is satisfied by a durable **audit notice**
  (`memory-md-purge-notice.json`) surfaced at the next attach — NOT by withholding the
  purge. **Daily logs are never deleted.** Under a non-vector memory profile there is
  no search index to purge, so this is a documented no-op (the hand-edit still
  self-heals the curated copy on reload).

- **Consolidation suggested at session end.** The daemon cannot run an LLM
  consolidation sub-turn (it has no provider headless), so it **queues** a durable
  "consolidation-due" marker (`consolidation-queue.json`, latest-only) referencing the
  daily-log slice to consolidate. It is **never auto-applied**. When a TUI later
  attaches (Story 12.2), the marker surfaces through the existing 11.2a
  propose→confirm consolidation card — no new approval grammar, and again **daily logs
  are never deleted**.

Both queue files live under `{workspace}/.rustain/`, are written atomically
(temp→rename), and are latest-only so repeated boundaries don't grow them.

## Crash records & recovery

When the daemon (re)starts and finds a **leftover PID file whose process is dead**, it
treats that as an unclean exit (graceful shutdown always removes the PID file, so a
leftover one means the previous instance died via panic / SIGKILL / OOM / power loss).
It records the crash, logs a recovery line, then starts normally — it never refuses to
start or requires manual cleanup.

Two artifacts, both under `{workspace}/.rustain/`:

- **`daemon-crash.json`** — the latest crash only (machine state `daemon status`
  reads). Overwritten atomically each crash. Carries a bounded `restart_count` and the
  recent crash timestamps (`last_n_crash_unix`, cap 5) so a crash **loop** is visible
  in a single read without unbounded growth. `reason` is `"stale-pidfile"` for
  restart-side detection or `"panic: <message>"` for the panic path.
- **`crash-<ts>.log`** — immutable timestamped backtrace files (the forensic trail,
  written by the panic path). Capped to the newest 10 so a tight crash loop can't fill
  the disk.

Read the last crash via `daemon status`:

```sh
rustain daemon status          # human: a "Last crash:" line ("none" when clean)
rustain daemon status --json   # scriptable: a "last_crash" object (null when none)
```

`last_crash` / `restart_count` are how you diagnose a flapping daemon: a high
`restart_count` with tightly-clustered `last_n_crash_unix` is a crash loop — check the
`crash-<ts>.log` backtraces (panic) or `journalctl --user -u rustain-<hash>` (systemd).

## PID-ownership hardening (no innocent kills)

After a crash the dead PID can be **recycled** by an unrelated process. `stop` /
`status` / the already-running guard verify ownership before acting: the PID file
records a self-authored **nonce** and the **boot id**, and both platforms introspect
the live process before acting:

- **Linux:** `/proc/<pid>/comm` exact-match + `/proc/<pid>/cmdline` daemon-body token
  + `/proc/<pid>/environ` nonce round-trip. Zombie detection via `/proc/<pid>/stat`.
- **macOS:** `kinfo_proc` via `sysctl(KERN_PROC_PID)` for `p_comm` exact-match +
  `p_stat == SZOMB` zombie detection + `kern.boottime` boot-id; `KERN_PROCARGS2` via
  `sysctl` for `cmdline_args` + `env_nonce` round-trip through a pure
  `parse_procargs2` parser (compiled and fixture-tested on all targets).

A recycled/foreign PID is treated as **stale** (reclaimable), never `Running` — so
`stop` never signals an innocent process. `ownership_ok` precedence is unchanged.

## Platform support matrix

| Platform | TUI | Daemon supervision | CI evidence |
|----------|-----|-------------------|-------------|
| **Linux** (Tier 1) | Full | systemd `Restart=on-failure`, CI-proven | `ci.yml` unit tests every PR (the systemd L3 test below runs by hand; no hosted nightly, D-139) |
| **macOS** (Tier 2) | Builds + unit-tested | launchd `KeepAlive` — see NFR50 outcome below | `nightly-proofs.yml` `macos-unit` job, per release candidate (the launchd L3 test below runs by hand; no hosted nightly, D-139) |
| **Windows** | Not supported (NFR33) | Not supported | — |

## Verifying auto-restart (NFR50)

- **Generated policy** (every CI commit): template-content unit tests assert the
  rendered unit/plist carries `--foreground`, `Restart=on-failure` / `StartLimit*`,
  and launchd `KeepAlive { SuccessfulExit = false }`.
- **Detect + record + announce** (every CI commit): an in-process simulated
  crash-recovery cycle test (dead PID in the PID file → start → assert the crash
  record + `status --json last_crash` + normal startup).
- **Real init system — systemd** (run by hand; the hosted `nightly-daemon.yml` was removed in D-139):

  ```sh
  cargo test --test daemon daemon_crash_recovery::daemon_real_systemd_recovery_system -- --ignored --nocapture
  ```

  Uses `--system` scope + passwordless `sudo` on `ubuntu-latest` (no user session
  needed). Installs the unit, `kill -9`s the daemon, asserts systemd relaunches it AND
  the relaunched instance records the crash. Wait budgets are env-overridable
  (`RUSTAIN_L3_PID_WAIT_SECS`, `RUSTAIN_L3_CRASH_WAIT_SECS`).

- **Real init system — launchd** (run by hand on macOS; the hosted `nightly-daemon.yml` was removed in D-139):

  ```sh
  cargo test --test daemon daemon_crash_recovery::daemon_real_launchd_recovery -- --ignored --nocapture
  ```

  Bootstraps the plist into `gui/$(id -u)`, `kill -9`s the daemon, asserts launchd
  relaunches it. 60s poll budget accounts for launchd's default `ThrottleInterval`.

- **Local `--user` test** (for real-session/local runs):

  ```sh
  cargo test --test daemon daemon_crash_recovery::daemon_real_systemd_recovery -- --ignored --nocapture
  ```

### CI lane signal policy

- One automatic retry per job maximum (green-on-retry logged with cause in the
  `$GITHUB_STEP_SUMMARY`).
- ENVIRONMENT-gap panics (precondition guard fired) are waivable with written cause.
  **Assertion failures are never waivable.**
- Two consecutive scheduled reds = quarantine issue filed + gate RED.
- `continue-on-error` is banned — an ignored lane gets deleted, not muted.

### Epic-12 close gate (historical)

This gate was met at the time. Since D-139 `nightly-daemon.yml` is deleted and the L3 tests run by hand.

One green `workflow_dispatch` run of `nightly-daemon.yml` (both jobs, job-level reads)
is required before Epic 12 closes. The evidence table in the Dev Agent Record captures
run URL + run ID + commit SHA for each lane. Escape hatch: if two distinct cron
cadences ever become necessary, split into two workflow files rather than reintroduce
schedule-string `if:` guards.

## Templates

The checked-in templates the generator embeds (`include_str!`) live in
[`dist/`](../dist):

- [`dist/rustain.service.template`](../dist/rustain.service.template) (systemd)
- [`dist/com.rustain.daemon.plist.template`](../dist/com.rustain.daemon.plist.template) (launchd)

## Telegram channel setup (Story 12.3)

Telegram is a **daemon-only** channel adapter. Outside the daemon the local session
uses `terminal` and shows a notice; Telegram messages enter through the daemon and
appear in attached scrollback with the `[telegram]` prefix. Explicitly selected
Telegram configuration that cannot be composed makes daemon startup fail before
the PID file is written.

1. Create a bot with Telegram's **BotFather** and copy the bot token.
2. Add a channel adapter to the active profile:

   ```toml
   [channels]
   adapter = "telegram"

   [channels.config]
   bot_token = "7123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghi"
   allowed_chat_ids = [123456789]
   ```

3. Prefer keeping the token out of profile files in production:

   ```sh
   export TELEGRAM_BOT_TOKEN="7123456789:..."
   ```

   The profile still needs `[channels] adapter = "telegram"` and
   `allowed_chat_ids = [...]`; the environment variable only overrides `bot_token`.

Release assets from v0.5.0 carry Telegram; source builds must enable it:

```sh
cargo install --path . --features telegram
```

Only `allowed_chat_ids` are accepted. Unknown chats are ignored. Non-text Telegram
messages receive a short "Text messages only for now" reply; media support is a future
adapter extension.

Replies include the whole turn's text and public tool-use labels, but never tool
results. An unfinished turn is identified in the reply. Telegram turns are refused
at the daily budget; see [budget configuration](configuration.md).

## Slack channel setup (Story C-12)

Slack is a **daemon-only** channel adapter for direct messages to your own Slack
app. Outside the daemon the local session uses `terminal` and shows a notice; Slack
messages enter through the daemon and appear in attached scrollback with the
`[slack]` prefix. Explicitly selected Slack configuration that cannot be composed
(missing feature, missing token, empty or invalid allowlist) makes daemon startup
fail before the PID file is written. A profile selects one channel adapter, so a
profile uses either Telegram or Slack, not both.

Rustain connects **outbound** over Slack Socket Mode. There is no public endpoint,
listener, webhook or request URL to expose.

1. Create a Slack app and enable **Socket Mode**.
2. Create an app-level token with the `connections:write` scope. This is the
   Socket Mode app token.
3. Under OAuth & Permissions add the bot scopes `chat:write` and `im:history`,
   install the app to your workspace and copy the bot token.
4. Under Event Subscriptions enable events and subscribe the bot to `message.im`.
5. Under App Home enable the **Messages Tab** so people can message the app.
6. Add the channel adapter to the active profile with the Slack member IDs allowed
   to talk to it (an ID looks like `U012ABCDEF`; letter case is kept as written):

   ```toml
   [channels]
   adapter = "slack"

   [channels.config]
   allowed_user_ids = ["U012ABCDEF"]
   ```

   `rustain init` can write this profile section for you. It only ever writes the
   profile, never credentials.
7. Provide both tokens through the environment of the daemon process. Slack
   tokens are never read from the profile, and there is no inline-token fallback:

   ```sh
   export SLACK_APP_TOKEN="<app-level token from step 2>"
   export SLACK_BOT_TOKEN="<bot token from step 3>"
   ```

Release assets from v0.6.0 carry Slack; source builds must enable it. Slack is
not part of the default feature set:

```sh
cargo install --path . --features slack
```

Only app direct messages from `allowed_user_ids` are handled. A sender who is not
on the allowlist gets no reply. Replies include the whole turn's text and public
tool-use labels, but never tool results, and are posted in the same DM as one or
more ordered `chat.postMessage` chunks of at most 3,000 characters each.

Limits: at most eight DMs wait for the agent at once (more are dropped and logged,
without a reply), incoming text is cut at 8,192 characters, a reply at 30,000, and
a chunk that fails to post is not retried (its outcome may be unknown, and a retry
could duplicate it); the rest of that reply is dropped. The WebSocket does not
follow `HTTPS_PROXY`; the Web API calls do.

To receive completion notices in an app DM you control, set
`notification_dm_channel_id = "D012ABCDEF"` in `[channels.config]`. This is
optional and separate from the user ID allowlist for incoming messages. Slack
receives only a completion summary, never the underlying scheduled result. A
scheduled job also needs `forward = true`. With no DM destination, Slack sends
no unattended notices.

The link reports a health state of `connecting`, `connected`, `reconnecting` or
`offline`. In an attached session, `Ctrl+X, A` shows that state (trusted-local
attachments only). The link state reaches the client as a frame that clients from
before this release cannot decode: the TUI client and, from this release, the
`--plain` client skip a frame they cannot decode and stay attached, but an older
`--plain` client ends the session with `[daemon protocol error]`. After a dropped
connection the adapter reconnects with at most five retries (1, 2, 4, 8 and 16
seconds apart) before it goes `offline`; a successful reconnect resets the
budget. `SLACK_APP_TOKEN` and `SLACK_BOT_TOKEN` are
redacted from the environment of child tool processes, like the other channel
credentials.

## Cron scheduler setup (Story 12.4)

Cron is a **daemon-only** scheduler. Outside the daemon the local session uses
`none` and shows a notice. The daemon surfaces completed results to attached clients
with `[cron]` origin and an inline `[cron: job-name]` label. Release assets from
v0.5.0 carry cron; source builds must enable it:

```sh
cargo install --path . --features cron
```

Select the adapter in the active profile:

```toml
[scheduler]
adapter = "cron"
```

Jobs live in a separate config file:

```toml
# ~/.config/rustain/cron.toml
[[jobs]]
name = "morning-briefing"
schedule = "0 9 * * *" # 09:00 every day, five-field cron, 0=Sunday
prompt = "Summarize yesterday's commits and today's calendar"
forward = true          # optional: forward result to the loaded channel
timeout_secs = 600      # optional; 1..3600, default 600 seconds

[[jobs]]
name = "hourly-healthcheck"
schedule = "0 * * * *"
prompt = "Run the project health checks and report failures"
# forward defaults to false: result is stored in the cron session and surfaced on attach
```

Missing or malformed `cron.toml` does not crash the daemon; it logs and runs with
zero scheduled jobs. Invalid job schedules or timeouts are skipped individually.
Other scheduler composition errors fail daemon startup before the PID file.

Reload after editing `cron.toml`:

```sh
kill -HUP $(cat <workspace>/.rustain/daemon.pid)
```

`forward = true` is best-effort. Telegram sends the result to its first allowed
chat, including response text and public tool-use labels but no tool results.
Slack sends only a completion summary, and only to an explicitly configured
notification DM. With forwarding off or no configured destination, results
still persist and completion notices appear for local attachments. Timeouts
and failures produce visible `[cron: ...]` markers with any partial reply. Provider, runtime
and ledger error details are logged locally rather than included in those
markers. Daemon shutdown signals cron immediately, stops admission of new jobs,
keeps its own five-second grace, and saves a shutdown marker without forwarding.
Cron turns already admitted before the shutdown signal follow the existing
cancellation and teardown path.

Cron and Telegram refuse new unattended turns when today's configured daily
budget is reached, or when a configured limit cannot be checked because the usage
ledger is unreadable. Existing turns finish. Corrupt individual ledger lines are
logged and skipped; one torn line may therefore omit one call's spend. With no
daily limit, this check is disabled.

## Attach & turn runtime (Story 12.2b)

Since 12.2b the daemon is a **headless turn-processing agent**, not just a memory
process. It holds one per-process conversation and drives turns over a framed,
versioned wire protocol on its Unix socket.

The [agent-proposed message decision](a2a.md#agent-proposed-messages-standalone-and-attached-tui)
uses the daemon's own A2A egress and a construction-owned, in-memory proposal
registry. Raising returns immediately without holding the turn lock. Only the
authenticated TrustedLocal read-write writer that opts in to proposal decisions
receives the exact snapshot and can choose Send or Dismiss. The rich TUI opts in
after `AttachAck`; `--plain` does not. Review is owned by the decision frame and
sends nothing. `Esc` defers the decision; `Ctrl+X q` opens the Needs-you list
to return to it. A generic `ApprovalRequest`, YOLO, grants, subagent policy, peer context
or elapsed time never authorizes a proposal. No capable writer (including plain,
read-only or Peer-only attachments) means refusal at raise, not a retained
invisible proposal.

Detach or replacement retains a pending proposal and re-emits it when the next
trusted writer opts in. Conversation reset/close, shutdown and process restart withdraw
it without peer I/O. A full writer queue produces an explicit terminal protocol
error and closes the connection, retaining the proposal for the next writer;
this same terminal-close/retention rule also applies to exact tool approvals.
Saturating the eight-send limit refuses Send while leaving its proposal pending for an
explicit human retry. Decisions enter the operator FIFO and stale-writer fence;
duplicate or unknown decisions cannot create a second send.

An accepted Send retains its deciding response endpoint across connection EOF;
writer-replacement and decision-identity fences still apply. Disconnecting is not
a second authorization and cannot retarget a later proposal.

Received-item decisions prefer a configured policy label, then the durable bound-ingress
alias when present, then the original principal label. The alias is display-only:
it changes neither the policy principal nor consent and does not assert a person's
identity. **View item** opens the associated item from its decision frame.

### Attaching a client

```sh
rustain daemon start          # start the background daemon
rustain daemon attach         # connect the rich multi-channel TUI (default)
rustain daemon attach --plain # connect the minimal line-based client (scripting)
```

`attach` performs the protocol handshake and opens the **rich multi-channel TUI**
(`run_attached`, Story 12.2c): the daemon's full current-session transcript
rendered bottom-anchored with an honest `— session start — · Earlier sessions not
loaded` top boundary, dimmed `[terminal]`/`[telegram]`/`[cron]` channel-origin
prefixes in attach-mode scrollback (provenance that survives re-attach), an
`attached` status indicator, and a `^X d detach` hint. Type a
message and press Enter to submit. **`Ctrl+X d` or `/detach` detaches** (attached
client only; `Esc`, `Ctrl+D` and `Ctrl+C` never detach — `Ctrl+C` stops the active
terminal turn, or asks before quitting when idle, and `Ctrl+Q` / `q` in Chat ask
before leaving when work or a draft exists). Quitting exits this client only; the
daemon keeps running. `Ctrl+X` opens the same untimed, complete chord menu as the
local TUI (`?` help, `l` log, `n` Notifications, `x` Clear toasts, `q` Decisions,
`Enter` send; panels that are local to a standalone session answer with an
explicit unavailable result and the real remedy; the attached client has no
decision pane, so `q` answers "No decisions waiting in this client"), and a bare
`?` types a question mark in the composer. Notices (daemon errors, read-only
refusals, connection results) are toasts that expire on their own and stay in
the Notification Log (`Ctrl+X n` or `/notifications`); `Ctrl+X x` clears the
visible toasts. There is no `daemon detach` CLI verb
(detach is a client keybinding or `/detach`).
The daemon and any in-flight turn keep running across detach (the turn is driven on
the daemon-owned event bus, not the socket, so it completes and persists).

The TUI holds **no local agent core** — it forwards each turn as a
`ClientFrame::UserMessage` (the `SocketTurnDriver`, the second `TurnDriver` impl)
and renders the daemon's streamed events through the same `reduce()` path the local
TUI uses. Memory recall rides a normal daemon turn (no client provider needed).

**Multi-attach** is read-only: the first trusted-local writer holds the write slot;
later attaches are granted `ReadOnly` (daemon-enforced — ordinary read-only writes
are refused with `ProtocolError::ReadOnly`; tool decisions use `ApprovalRefused`).
A read-only client shows a persistent `read-only — another client holds write` status segment, a one-time notice, and an
inert (dimmed `read-only — can't send here`) input box. Promotion happens by the
next *new* attach after the writer detaches.

On writer-attach the daemon drains the Story 12.1c boundary queues onto the event
stream: a MEMORY.md **purge notice** (`N facts removed from MEMORY.md …`, consumed
once) and, when a consolidation-due marker is pending, the **rich consolidation card**
(Story 12.2d). The daemon generates proposals with its own provider (post-`AttachAck`,
off the NFR49 handshake path), retains them keyed by the marker's `queued_at_unix`, and
pushes a `DaemonFrame::ConsolidationProposed { token, proposals }` to the **writer only**.
The attached TUI renders the same bottom-anchored `[mem] Consolidate memory — N proposals`
card the local TUI shows (`[y] promote all  [n] decline`); the reply rides back as a
`ClientFrame::ConsolidationResolve { token, accept }`. Apply is **daemon-authoritative**:
the client never echoes fact content — the daemon re-scans its own retained proposals for
secrets and writes them through the single hardened memory port, then clears the marker.
The resolution **token** is a confused-deputy guard (a stale/superseded resolve is
refused, writing nothing), and a read-only attachment that sends the mutation frame is
refused with `ProtocolError::ReadOnly`. Re-attaching the same marker **reuses** the
retained proposals (one generation per marker, not per connect); a new boundary marker
evicts the old set and regenerates. A transient write error or generation timeout leaves
the marker in place to retry on the next attach (never silent-loss). Per-item accept is a
future fast-follow (AI-12.2d-2) — the wire already carries a stable `ProposalId` per
proposal so that lands client-side with no protocol change.

`--plain` selects the minimal line-based stdin/stdout client (Story 12.2b
`run_attach`) for scripting / non-TTY contexts: it prints the conversation as it
streams and submits a turn per line; Ctrl-D detaches. It remains an ordinary
authenticated writer, but cannot submit proposal decisions. A model's proposal
therefore receives the no-surface refusal rather than creating a new pending card.

### The daemon's agent roster (Story 26.5)

A daemon that supervises child agents tells each trusted-local attachment about them: the
roster is the daemon's own, read from its registry, so it is the same from any working
directory the client attaches from. The first roster arrives right after the attach is
accepted, and a new one whenever a child is registered, finishes, fails, starts waiting for
an answer or is removed (an unchanged roster is not sent again). The writer receives every
agent (label, state, age, wait reason, usage); a read-only attachment receives only how many
agents there are and how many are running, never a name or an id, and shows them as
`Agents <running>/<total>` on the mission strip. A Peer-tier attachment receives nothing.
The attached strip names the agents that are waiting for the operator (`Asks you: …`). A
failed child stays in the roster after its node is removed (the newest 32 are kept), so a
failure is not lost. A frame carries at most 256 rows, agents that wait or failed first, with long
labels clipped; the counts are always the whole roster's, and the strip says how many agents
are unlisted. While an agent is registered, its removal or status change is sent to the
writer only (a read-only attachment and a Peer no longer receive the subagent capability
events that name it).

The roster is one more kind of event frame, like the channel link state above: a TUI or
`--plain` client built before this release cannot decode it and, like that frame, either
skips it and stays attached or ends the session with `[daemon protocol error]`, depending
on the client. A client from this release decodes and uses it.

The writer's attachment also shows the daemon's **Agents** tab (`Ctrl+X s`): the daemon's own
children and the paired server agents it follows, in the daemon's order (needs you, waiting on
someone else, working, finished; oldest wait first), each row saying `local` or `remote`. A
paired peer's row says `peer, not owned`: status is only what the peer reports, and it gives no
authority. `Enter` asks the daemon to open the row's exact ask (a paired thread, or the
server's dialog card), or the child's page; `n` and `Ctrl+X j` open the next ask (`n` stops at
the last, `Ctrl+X j` wraps). `Enter` on a paired row with nothing waiting opens its
conversation. Every request names one target and the generation the operator saw, and the
daemon checks the connection's writer lease and that target again before it shows it: a
read-only attachment is sent counts only, so it has nothing to open. The roster only opens;
a reply, a dialog's answer and a held message's release go through the thread, the dialog
card and the held-message card, each of which checks the lease itself. An agent that asks
twice counts once; a daemon connection that ends leaves the last report marked stale and
opens nothing from it. A standalone session follows the same roster only when its owner has
turned status collection on in the user configuration (off by default): with it off, a
standalone session shows no paired row and `Ctrl+X j` visits only its own agents (a paired
server's question still arrives in its conversation). With it on, the standalone session
holds a writer connection to the daemon for the whole run, so `rustain attach` from another
terminal is read-only meanwhile; it never takes a lease another client holds. A standalone
jump is one cycle over its own agents and the paired servers' asks, oldest wait first.

**Instructing a local child (Story 26.5, protocol 30).** In a build with `local-engage`,
`Enter` (or `Ctrl+X j` on a child that asks) on a local child's row of the attached Agents tab
opens the same agent page the standalone terminal has, with the same private instruction
editor (`e`; `Ctrl+X Enter` sends). The attached client holds no registry, so the page shows the
roster row and the page the daemon sent when it opened, and a send is one
`ClientFrame::InstructChild` (a request number, the editor's correlation, the child's agent id
and the text, which prints only as its length) answered to that connection alone by
`DaemonFrame::InstructResult`. The daemon judges it at its effect, with the authority it applies
to every writer act: the connection must be trusted-local, read-write and hold the writer lease
(checked at dispatch and again immediately before the hand-over), so a read-only attachment, a
peer connection and a writer that lost the lease are refused and nothing is sent. The daemon
resolves the child itself: only a running, owned, local node of its own registry is instructed;
a paired peer's node, a child that has finished, one that is waiting or suspended, a name the
registry does not know, an empty or over-long (8 KiB) text and a mailbox that does not take it
are each refused in a sentence the page shows (`Daemon: ...`), and an accepted send ends at the
receipt `Handed to the daemon's agent · not read back`: the daemon keeps no journal of an
instruction, so nothing says the child read it. A connection that ends with a send unanswered
leaves it `Unknown`, never resent. A v29 build on either side is refused at the handshake. The
nodes it can instruct are the local children the daemon itself started (next section) while
they run; once one has settled, or after a restart, the old target is refused in words and
nothing is sent. Without `local-engage` the attached client does not offer the editor.

### The daemon's own local child agent (Story 26.11)

A daemon whose profile's tools adapter is `composite` offers its model the same foreground
`task` tool the standalone terminal has, and runs it the same way: one in-process worker on the
daemon's own provider and tools, blocking the calling turn until it returns its final text. It
is composed on the **first activity**, never at idle startup: an idle daemon holds no provider,
worker or extra process for it. A profile whose tools are not the composite (including the
`builtin-*` adapters, whether or not A2A peers upgrade them) is unchanged: no `task` tool, no
worker.

What starts a worker, and what does not:

- **Only the writer's own turn.** A launch needs the turn the local, trusted, read-write
  writer typed, a writer still attached, and that writer's **one-call approval** of the `task`
  card (the card shows the exact `description` and `prompt`). A paired peer's turn, a room's, a
  local session's, a cron job's, a channel message's, an ACP prompt and a child's own `task` call
  are refused in words before any provider request, whoever is attached and whatever the text
  claims. The gate is asked again immediately before the worker starts; losing the writer, a
  cancel or a daemon stop between the card and the start starts nothing. With no writer
  attached nothing starts. Approving the launch is not approving the worker's calls, and `a`
  on the launch card counts as once: no standing grant answers a launch.
- **A plain foreground worker only.** `description` and `prompt` are the whole input. A named
  agent, a resumed or background task, a model hint, an isolation request or any other key is
  refused naming the key, and a daemon configured with `[subagents] isolation = "worktree"`
  refuses every launch (it never substitutes the shared workspace). The worker holds the
  builtin tools only: no `task`, MCP server, peer tool, shared-memory, plan, skill-activation or
  question tool, and no reader of another task's spooled output. It carries the launching turn's
  taint. **A worker has a command tool (`Bash`) only where the sandbox confines the commands a
  child starts** (Landlock); under the no-op sandbox the model is offered none, so no command it
  could start would outlive its owner. A profile that excludes the builtin tools cannot delegate.
  A profile may narrow the worker
  further with `[tools.config.delegation] leaf_tools = ["Read", "Write", "Edit"]`: the worker
  then holds exactly those tools, advertised and enforced at dispatch, and a call outside the
  list is refused as an unavailable tool. `leaf_tools = "none"` gives the worker no tool at all
  (an empty list is refused, never read as that). The list only narrows, and a daemon whose
  `delegation` table has another key or whose list is empty, blank or not a list of names (or
  the word `none`) does not start. `[tools.config.delegation] enabled = false` offers no `task` at all and starts
  nothing. `rustain try` writes both for its actors (hq may delegate, srv may not; hq's worker holds
  no tool) so the one worker its replay allows runs no command and starts no process
  (`docs/try-it-pack.md`).
- **The worker's calls are the writer's.** A call of the worker that needs approval raises the
  ordinary exact-input permission card to the writer, with the worker named as its source. No
  standing grant (tool, server, session or workspace file), no `subagents.auto_approve` and no
  `a` answers it: `a` counts as `y` (once) and saves nothing. A read-only mirror, a peer, a share
  link and a channel reply cannot decide it or read its input. Detached when the worker's call is
  raised: only a read-only call proceeds and a mutating one is skipped, with the same note as any
  unattended call. Already offered before the writer left: the card is retained without a
  timeout and issued again, in order, only to the next writer.
- **Cost and limits are the standalone ones.** Every model attempt of a worker is charged once to
  the daemon's session usage ledger, on the route that served it, and the configured
  `[subagents]` allowances (`child_token_limit`, `child_cost_limit_micros`, `child_time_limit_secs`),
  the live-worker caps and the delegation authority apply as in the terminal. An unpriced
  attempt under a cost cap is refused before it is sent. A configured daily spend cap
  (`[budget] daily_limit_usd`) holds every provider request the daemon makes, its own turns'
  (the first request and each continuation) and its workers', on one path: before the request is
  sent it holds its worst case (the prompt ceiling and the request's output maximum at the
  route's highest applicable rate) against what the usage ledger already shows for today plus
  every other request in flight. A request that does not fit, whose model has no price (or only a
  model-only tariff that several provider entries share), or when today's spend cannot be
  verified, is refused before it is sent, with no ledger row. The hold is given back only by the
  request's own ledger row, so the day's ledger total plus all concurrent holds never passes the
  cap. A response counts as measured only when the provider's own terminal record arrived;
  a request whose usage was not proved (an interrupted turn, a cut connection, an error after a
  usage snapshot, a failed open) is written with its worst case as its counters, provenance
  `unknown`, and keeps counting after a restart. A hold is a file in `usage-holds/` of the data
  directory, made durable before the request is sent; the request's own ledger row, which
  carries the hold's identity (its timestamp, serving provider entry, session and child), is what
  removes it. Admission, under one advisory lock on that directory, sums today's ledger and every
  hold there, whichever daemon made it, so daemons that share a data directory share one cap. A
  daemon holds a lock on its own owner file while it runs; a hold whose owner file can be locked
  belongs to a dead daemon (a failed append, a kill with the request in flight) and is turned
  into its one conservative row by the next admission, unless the attempt's own row is already
  in the ledger. A hold or directory that cannot be read refuses the request. A parent request is
  priced by the provider entry that serves it, never by the router in front of it, and a capped
  turn never resends a request that may have been billed. A request that the operator revoked
  before it was sent, or that the room refused, gives everything back and writes no row.
  A provider that adds framing above the estimate the hold uses (the one the per-worker
  allowance uses too) can bill a little more than was held. A daemon without a cap holds nothing
  and writes nothing.
- **The worker's answer is the writer's.** A turn in which a worker answered is private to the
  attached writer as a whole: the answer may quote what the operator told the worker, and the
  parent's continuation may reflect it. A read-only mirror, a peer or a share link is sent
  neither live; the attach snapshot and paged history keep the rows in place with a neutral
  line, and the marking is stored with the conversation, so it holds after a restart. Later
  turns that quote it from memory are not covered.
- **Stop.** Interrupting the turn or stopping the daemon cancels the worker and its pending
  cards, waits for it to settle and frees its slot before reporting the stop; nothing of it runs
  afterwards. A stop closes delegation first. If the end of a worker or of the processes its
  commands started cannot be proved, an interrupt says so as an error notice, is not a clean
  stop and launches no further worker until the daemon restarts, and `daemon stop` exits with an
  error instead of `Daemon stopped`.
- **Restart.** A worker is never resumed. Its journaled node history, the conversation, the
  spool and the usage records stay as recorded; a worker that was still running is marked
  cancelled (only the daemon's own workers are touched, once, after a note per worker is
  saved), and the next attach reads `Interrupted by restart; not resumed` in the
  conversation. Its mailbox, approvals and model continuation are gone, and the old row refuses an
  instruction.

The delegation authority is admitted at the first activity from the same per-user store the
terminal uses; a workspace whose authority another process holds or whose history cannot be
verified gets no `task` tool, and the daemon log says why.

**Room items (Story 28.6).** What a shared room asks of this operator is a sixth roster source,
read from the room's own record and invites. Each item is one row under NEEDS YOU, said as
`room` (`docs room: bundle, revision 2 room bundle to decide`), counted once and owning one
exact target; a paired member that is also in the room keeps its one row and says `in room <name>`,
and a member that is not paired never gets a row. Items go first in NEEDS YOU, in this
order: a call of your own agent waiting for approval, a bundle, a conflict, a disagreement, a
member's call the creator may answer, a proposal to close a discussion you opened, a room
invite; within a kind, the oldest wait first. Only the creator or a co-operator is given the
bundle, conflict and disagreement items. `Enter` on the row and `Ctrl+X j` ask the daemon to open
the item: it reads the room again, and opens only when the item still waits for this writer; a
replaced bundle revision, an answered conflict or a withdrawn invite is `Stale` and nothing
opens in its place. The client then brings that room's own decision card in front. A read-only
attachment is sent the count only. The room's name and labels are other members' words and
reach a row clipped and made safe.

The roster frames are protocol version 28 (shared with the approval fallback frames); the room items above, and the room target and detail they carry, are version 29; the instruction to a local child below is version 30. The daemon joins five sources (six with a room), each replaced whole
at its own watermark: the pairings that qualify now, its own children (priced from their own
operations, never guessed), what paired hosts reported, the asks and held messages of the paired
conversation, and the dialogs a guest link really offered the writer's reader. A reported
`blocked` is shown as waiting (`waiting for its operator: a permission (no control link)`, or
`waiting for its operator` when no reason was sent) and is never a card: only an ask, a held message, an offered
dialog or an uninspected failure puts an agent under NEEDS YOU, and a revoked pairing, a closed
offer or a lost writer lease takes its targets away. `DaemonFrame::Roster` is a whole
replacement (the first one after attach is sent even when empty); the writer gets rows and
exact targets, a read-only attachment the tally alone, a Peer nothing. `ClientFrame::Roster`
carries a request number, and its answer `RosterResult` the same number to that connection
alone. Opening a failed child's page is what settles that failure, once the page was queued. A
row's control (`control.nodeId`, the card's actions) in a peer-row frame goes to the writer
only; a read-only attachment is sent the row without it, live and in the attach snapshot.
A paired host that has not reported, or was not heard from in time, is listed below the four
groups as `state not reported` or `unreachable (last report: ...)` and counted in none of
them. A price travels only when both owners switch `cost` on for that session: this host
reports the session's measured spend (its own usage ledger at the configured prices; nothing
at all when a row is unpriced, and no allowance), and the collecting host shows it as
`peer-reported` and drops it at the next tick when its own switch goes off. A child's row
shows its own spend against its own allowance (`$0.42 of $2.00`), what the allowance was
charged for work whose usage was not established (`charged ..., not measured`), and
`spend not reported` (`spend n/r` at narrow widths) when nothing was measured. Status
reporting stays off until the owner turns it on in the user configuration.

### Lazy runtime (NFR46)

`composition::build_daemon_core` eagerly composes only the cheap, connection-free
parts (memory, session storage, a `Normal`-mode security policy, persona) and
captures a `TurnRuntimeFactory` behind a single `OnceCell`. The live
provider/tools/scheduler/approval runtime is built on **first activity** and never
again (build-once), so an **idle daemon holds no live provider connection** and
stays under 30 MB. The laziness invariant is checked two ways: a fast in-process
unit gate (build-counter `0 → 1 → 1`) on every PR, and the `#[ignore]`d release
idle-RSS gate on the systemd nightly lane.
Refused tool-approval responses do not initialize this runtime: authority is
checked first, and pending-request lookup uses only an already-built runtime.

The profile's persona file (`[persona] config = { file = "…" }`, see
[profiles.md](profiles.md)) is read **once, at daemon start**, by the eager part; a
missing or unreadable file fails `daemon start` (the foreground process prints
`rustain: daemon failed: composing daemon core: …`) and the first-activity factory
reuses the same text, so editing or deleting the file later changes nothing until
`daemon stop` + `daemon start`. The daemon carries no workspace project context.

**MCP servers (Story C-3).** When the profile's own tools adapter is `composite`,
the servers resolved from the profile and `<workspace>/.claude/mcp.json` (read
once, at daemon start: edit them, then `daemon stop` + `daemon start`) are composed
like the TUI does. Their children start on **first activity** (at boot for a
profile with a `cron` scheduler, in the background, never delaying readiness); an
idle daemon spawns nothing. The first turn waits up to 15 s for the initial
connect attempts to finish (`waiting up to 15 s for N MCP server(s) to settle` in
the daemon log), then proceeds with whatever connected. A server that fails to
start, handshake or list tools is dropped alone (a `warn` naming it in the daemon
log); the others, the turn and the daemon continue. A server that dies after
connecting stays listed until restart (no mid-session reconnect). Every `mcp__`
call follows the headless approval policy below. On shutdown the daemon closes MCP
admission, then disconnects every client concurrently within 3 s (the transport
close waits up to 2 s, then kills the direct child; closing stdin delivers no EOF,
a known pre-existing limitation). Every still-live child is then SIGKILLed through
its pidfd (Linux 5.3+; never a bare pid) and observed to exit, concurrently under
one shared ≤ 1 s deadline. Since Story 23.1 each server leads its own process group
and runs under the sandbox ceiling (see "Sandbox" below): the group, wrapper
descendants (`sh -c`, `npx`) included, is SIGKILLed first while the server is still
alive. Processes that call `setsid`, and descendants orphaned after the server
exited, are not stopped; they stay confined
(`DF-23-1-MCP-SETSID-ESCAPEES-NOT-STOPPED`, trigger 23-10).
A child that cannot be stopped (no pidfd, a failed syscall, other platforms) is
logged (`could NOT be stopped`), stays tracked, and PID-file removal proceeds
best-effort; what then happens to it is only what its owner does (`kill_on_drop`
sends SIGKILL when the transport is dropped; nothing confirms it).
This runs beside the boundary flush, before the PID file is removed (`daemon MCP
shutdown: N closed, M killed`). MCP child stderr is inherited, so it lands in the
daemon log. A non-composite profile logs
`hosts no MCP servers; N configured MCP server(s) not composed`; the A2A-upgraded
composite stays MCP-free.

### Headless approval policy

The daemon has no human at a prompt, so tool approval (Story 12.2b AC6):

- **Attached TrustedLocal writer** → a writer-only `ApprovalRequest`, ordered
  exact-input chunks and an explicit completion boundary. The client renders the
  permission card and can Review the complete pending input before replying.
  There is **no reading deadline**. Read-only mirrors and Peer-tier attachments
  receive neither the approval card nor these chunks.
- **Detach, replacement or a full writer queue** → pending tool approvals remain
  pending. A full queue publishes a terminal protocol error and closes the
  connection, never silently dropping or denying its approvals. After the next
  trusted-local writer's `AttachAck`, requests are reissued in request order from
  the authoritative pending input, with fresh chunks. If replay itself fills the
  queue, the same close-and-retain rule applies.
- **Waiting turns** → a retained approval keeps the turn lock. Later operator and
  channel turns, `/clear`, notify-and-draft generation and inbound A2A peer turns
  queue behind it until a writer decides or shutdown cancels it. Cron completions
  are committed by the forwarder and do not queue behind that lock. A read-only
  attach reports the point-in-time retained count as
  `<N> approval(s) waiting for the writer`, without a decision card.
- **Unattended at raise** (or never delivered and recovered by lag rescan with no
  writer) → **deny-by-default**: read-only/`Safe` tools auto-proceed once; anything
  mutating is denied and recorded as a visible, resumable transcript note
  (`⏸ Skipped: … needed approval — no one was attached`), surfaced on the next
  attach as an "N actions waiting on you" count. Detach never invokes this policy.
  `Yolo` is unreachable headless.
- **Decision authority** → only the connection that received the request and is
  still the registered TrustedLocal ReadWrite writer may decide. Other responses
  receive `ApprovalRefused` (`writerOnly`, `issuedElsewhere` or `noLongerPending`) and
  resolve nothing; duplicate decisions cannot execute a tool again. This control
  lane is independent of the operator turn FIFO. Sender-consent handling is
  unchanged and does not authorize generic tools or proposals.
- **Shutdown** → close approval admission, cancel every pending request with
  `RuntimeShutdown`, stop exact input delivery and join the daemon-owned approval
  gates. This includes requests waiting on the session-grant lock and runtimes
  first registered after the gate closes. A late decision executes nothing.
  An interrupted inbound admission is not an operator refusal: its durable pending
  record and parked node remain available to cold-restart reconciliation, which
  reports it failed with the existing restart detail. Shutdown does not authorize
  or resume that task.

### Standing grants

The daemon reads the operator's standing grants once, when its runtime is built at the first
turn: `[permissions] always_tools` and `always_servers` of the **user** `config.toml`. Unlike
the standalone terminal it does not read `.rustain/permissions.toml` in the workspace: a tool
can write that file, and a restart would turn the write into a grant. An MCP server grant
names the tool's server id as the permission chain sees it, `mcp__<server>` (for example
`always_servers = ["mcp__github"]`). Removing a grant from `config.toml` takes effect at the
next daemon start.

`a` on a permission card saves a tool grant into `[permissions]` of the user `config.toml`
(other values are kept; comments and layout are not; a `config.toml` that is a symlink is
written where it points). If the save fails, the grant holds for the session only and the
daemon log says so. A restarted daemon answers the same call with no card.

A standing grant answers only turns the operator started:

| Turn | A standing grant answers it | `a` on its card |
|---|---|---|
| Interactive (attached terminal) whose history holds only the operator's own text | yes | saves the grant |
| Interactive turn whose history holds a row a channel sender wrote (until `/clear`; a daemon restart restores that history, so it lasts) | **no** | counts as `y` (once), saves nothing |
| Cron turn, channel (Telegram, Slack) turn | **no** | counts as `y` (once), saves nothing |
| Peer, local-session and room turns, and turns that hold text those parties wrote (also tainted history) | **no** | counts as `y` (once), saves nothing |
| Share-link guest | a guest can allow one call or turn it down; no grant can be spelled | none |

The bar for channel text in the history is for grants only: the turn is not otherwise changed,
and the operator's hooks run as before. A cron job's reply is committed to the operator's
conversation as an assistant row; it does not bar grants, so a standing grant still answers
the operator's next turn.

No standing grant answers a local child agent's call, or the `task` that launches it (see
[The daemon's own local child agent](#the-daemons-own-local-child-agent-story-2611)).
`subagents.auto_approve` is unchanged; the daemon does not read it.

Two things are called unattended. A turn with **no writer attached** gets the
deny-by-default policy above. A **cron or channel turn** is never answered by a standing grant
whether or not a writer is attached. An operator turn that keeps running after the writer
detaches is answered by the loaded grants, so its granted mutating calls run and are not
denied as "no one was attached".

A channel reply (`approve`/`deny` from an allow-listed sender) is `y` or `n` only; it never
creates a grant.

### Sandbox (Story 23.1)

The daemon reads `[sandbox]` like every other root (see the README "Sandbox"
section). It resolves it once at boot for its permanently Normal mode and writes
the status line to the daemon log before any turn (for example `Sandbox on
(Landlock ABI 6): …` or `Sandbox unavailable: …`). On Linux with Landlock ABI 3+,
every Bash command a daemon turn runs, and everything it starts, can write only
inside the workspace, temp and cache directories and cannot read
`~/.rustain/auth.json`. Without a usable Landlock and `adapter = "auto"`, commands
run unconfined with that warning in the log; `adapter = "landlock"` then fails the
daemon's composition. The daemon process itself is not confined.

### Wire protocol

Frames use a `u32` big-endian length prefix and a `serde_json` body. The signed
attach handshake negotiates **protocol v24**; a client speaking another version
receives `VersionMismatch` (naming both versions) before proof verification,
registration or other attach side effects. There is no capability fallback: a v23
client and a v24 daemon, or the reverse, refuse each other and nothing is granted,
retried or downgraded. Upgrade the older side (restart the daemon after updating the
binary).
Version 24 adds the writer's guest-link frames (`ShareAct`, answered by `ShareResult`, and
the pushed `ShareReader`; Story 26.4). The share frames between two paired hosts are
`MessageKind::Share` envelopes (an older build refuses the kind); the answer to a frame is one
short token: `ok`, `refused:<word>`, or, for a claim or a resume, `granted:<role>:<d|->:<n>`
(the role granted, whether it may answer dialogs, and the connection generation, at most 40
bytes). The view and control roles are active in this build; a `Decide` is judged as the
holder's own and only for a control link made with the dialogs option, and is answered `ok`,
`refused:stale` (decided elsewhere, gone or changed), `refused:fenced` (the grant ended) or
`refused:notpermitted`. The issuer also sends a control link with dialogs `Offer` and
`Withdraw` frames and every link a `Counts` frame; each served link has one ordered sender for
them, and a resume sends again the withdrawals owed, the offers still open and the counts. A `Stop` is
answered `ok`, or `refused:stale` when the named turn is not the one running, and a `Turn`
frame (issuer to holder, no answer owed) tells a control holder the turn a stop can name.

Watching another host's session (Story 26.4, opt-in on both hosts: `sharing.enabled = true`
in `[sharing]` of the user configuration, set from the `/share` door, and paired
conversation on). On the server's attached writer, `/share` opens the door: `t` turns sharing
on, `v` mints a view link for one paired host (give the alias as `/share <alias>` when
several are paired), `x` twice revokes the selected one. The link
(`rustain://watch/v1.<host>.<id>.<secret>`) is shown once, in the door only, and `y` copies it
through the terminal's clipboard. On the other host's attached writer, pasting the link opens
the session reader; the paste never reaches the composer or
any log. The link is single use and names its one audience host; a second host holding the
text is refused, and a link not claimed within ten minutes is dead. The reader shows the
server's transcript as every peer is allowed to see it (prose, tool names and whether a tool
failed; never a tool's input or result text), then each new entry once. A message that came
from another party (a paired peer, a local session, a room, a background result) is shown as
a `peer` row with one fixed sentence in place of its words, on the first load and on every
reload, and not at all live; the link's mint frame says so. A broken connection
shows `Disconnected` and tries again by itself; it is never shown as ended. The grant ends,
for good, when the link is revoked, the pairing is revoked, the server runs `/clear` or
restarts, or sharing is turned off; the old link opens nothing afterwards. A server writer that
detaches does not end a link.

A control link (`w` in the door, a second press consents after the disclosure of what it lets
the holder do) also lets the holder say things to the agent and stop its current turn. On the
reader, `s` opens the Say field; `Tab` chooses steer, queue or interrupt (never hold), and
`Enter` sends it as an ordinary paired message from the holder's host to the server's, so the
server's own conversation policy decides: by default it is held for the server's operator and
the reader shows `held`, never success, and an interrupt is accepted only where the server's own
interrupt rule allows it (otherwise the receipt says it is not permitted). The receipt
follows the send in the receipt's words. `x` then `y` stops the one turn the agent is running
when `x` was pressed: a confirmation that arrives after that turn ended stops nothing, and a stop
never starts a turn or wakes the model. A view link is refused both, in words, on the reader,
and a forged Stop from a view link is refused at the server too; a Say is an ordinary paired
message, so the server treats it as it treats any paired host's. A Say and a Stop that did not
happen are said in words on the reader (a refused Say gives its words back, and only the newest
Say's receipt is shown); while the reader is not live or loading, `s`, `x` and `y` answer
`Input is off.` and a running turn is no longer shown. A Say followed by a Stop can end the
agent's step even where `can_interrupt` is refused: each half is allowed on its own. A stop
from a link is never silent on the server: its writer is told which host's link stopped the
turn, and the log says so. The reader is the attached writer's alone; the standalone TUI
answers `Watching needs the daemon: attach with rustain daemon attach.`

A control link made with the dialogs option (`d` in the door before the second press of `w`)
also lets its holder decide the ordinary dialogs of the agent. The holder sees the exact input
of each ordinary tool call that waits (for a write, its whole content; up to 16 KiB, a larger
call is a count only), on a card of its own, and may allow it once or deny it. An allow is
for that one call: the next call asks again, and nothing is remembered or added to any
grant. A question with two to eight choices is answered by choosing one; the agent gets the
label. Elevated and blocked calls, sender consent, other parties' and background agents' calls
are never offered: the reader shows a count of them ("Decisions wait on the host") and they are
decided on the server. A call that was already waiting when the link was claimed, the seventeenth
open call of a link and a call the reader cannot show whole are counts too. What the option
allows, said where the link is made: a later turn of the agent, one that follows something
the holder said, may raise a call the link is then offered, and a call that waits on a server
whose writer has detached may still be allowed by the link (the daemon's own rule still
denies the next unattended call). Whoever answers first decides: the server's writer and any
link answer one call once, and the late answer is refused as stale, in words, and never shown
as done. A decision is checked again where it takes effect (still pending, the same call and
risk, ordinary, the grant still live), so a revoke, `/clear`, a restart or turning sharing off
closes the cards and leaves the call to the server's writer. A decision made from another
host is never silent on the server: its writer is told which host's link allowed or denied
which tool (or answered a question), and the log says so; the server's work record stores it
as a policy resolution, not as the operator's. A question offered to a link waits only while a
holder took the offer, for at most five minutes, after which the turn ends as it did before
dialogs existed; the server's writer is told it waits on that host and can stop the turn.

Forwarded turn events reuse the existing `RawEvent` projection
(`ClientEvent = RawEvent`), followed by one daemon attach-audience projection.
TrustedLocal attachments, including read-only mirrors, retain tool arguments in
live events, snapshots, history pages and local peer rows. A mirror never receives
the writer's `ApprovalRequest`, exact-input chunks or Review and cannot decide.
Peer-tier attachments receive tool identity, status, results and prose, but never
tool arguments: `ToolEventWithheld` marks live calls, and `withheldToolInputs`
marks transcript calls in AttachAck and History. Their tool blocks show
`input withheld — not shared with peer attachments`; the corresponding `input`
key is absent, not replaced with a sentinel or an empty object. Every message
in a Peer-tier AttachAck snapshot or History page also has send authorization
reset to Unknown (omitted), including messages without tool calls. TrustedLocal
writers and read-only mirrors retain that fact. Live peer-row updates remain
TrustedLocal-only.


The underlying public event projection still omits sender-local team
action/settlement events and strips additive action references from legacy
dispatch events. It resets both authorship and send authorization on dispatch
and disclosure events, and send authorization alone on reply events; existing
reply authorship exposure is unchanged. Proposal inputs, results and scheduler
transitions remain omitted; structured internal conversation history retains them,
but attach snapshots, history pages and peer-row projections omit their private
tool-call data. This proposal privacy exclusion is independent of the tier rule.
Completed tool responses precede later assistant messages when model history is
rebuilt. Interrupted calls remain retained internally but are not replayed as
unmatched invocations.

For every tier, an input exceeding `MAX_FRAME_BYTES - MAX_FRAME_BYTES / 128`
serialized bytes reserves envelope headroom and is withheld from the tool block.
TrustedLocal clients show `input too large to show here (<size>)`; Peer-tier
clients keep their peer-withheld form. The writer receives the exact approval
input separately in ordered chunks. If a snapshot or History page is still over
the cap, the largest remaining inputs are withheld first as typed `TooLarge`
entries. An oversized initial `AttachAck` is bounded to a suffix of complete
transcript messages, followed by a `FrameTooLarge` notice; stored history is
unchanged. If the acknowledgement's essential metadata alone cannot fit, attach
fails with an explicit protocol error rather than an invalid first frame.
Other frames still over the cap are replaced by `FrameTooLarge`, naming their
variant and serialized byte count; later frames continue on the same connection.

The client speaks `ClientFrame`, including `Attach`, `UserMessage`,
`HistoryRequest`, `ApprovalResponse`, `Detach`, and the request-keyed team
commands `TeamSend`, `TeamFollowup`, `TeamBoard`, `TeamThread`, `TeamStatus`,
`TeamRetractPreview`, `TeamRetractDecision`, and `RevokeSenderConsent`.
`rustain team send` is a one-shot trusted-local writer client of `TeamSend`: it requires a free writer slot and leaves A2A composition, validation and the send journal to the daemon.
`EnableTeamProposals` is an additive v7 opt-in sent by a capable rich client after
its authenticated writer acknowledgement. It enters the same operator FIFO and
stale-writer fence as decisions; read-only and Peer connections cannot enable it.
The daemon answers boards, threads and the board re-rendered after a landed
retract with request-correlated `TeamViewChunk` frames (sequence numbers start
at zero) and a `TeamViewDone` frame naming the complete chunk count; clients
reassemble only the matching request and publish the view after a valid done
boundary. The stream applies backpressure through only the
originating connection's writer; it stops if that connection closes and does
not hold the command reader while chunks drain. Team request keys are limited
to 128 bytes. Each JSON frame, including escaped text and request overhead,
fits the 8 MiB `MAX_FRAME_BYTES` limit. Team status uses
`TeamStatusResult`; revocation uses `SenderConsentRevoked`; sends use
`TeamSendStarted` plus typed, per-recipient `TeamSendSettled` frames. A retract
preview answers with `TeamRetractPreviewed` (a card without any task, or an
answer); a landed decision streams the view and then `TeamRetractAnswered`.
Refusals use a `RecipientActionResult` targeted at the originating request key.

`TeamProposal` carries the sender-local proposal id, ordered aliases, semantic type
and body only to the trusted writer. `TeamProposalDecision` carries Send or Dismiss;
`TeamProposalClosed` reports dismissal, withdrawal or a correlated refusal.
Send uses the ordinary daemon send coordinator with the proposal id as its
request key, no subject, and sender-local `AgentComposed` dispatch provenance.
The deciding connection alone receives `TeamSendStarted`/`TeamSendSettled`, bound
to its native send block. Proposal/receipt DTOs remain feature-independent.

Team send and sender-consent revocation require a TrustedLocal read-write
attachment. Board and status are explicit TrustedLocal reads and are available
to read-only attachments. Peer-tier connections are refused for all four
commands. Team sends enter the bounded operator FIFO and a separate finite
daemon-owned in-flight limit. Once a send's action record is durable, it
continues across client detach; settlements remain journaled and are published
only to the connection that originated the request. A replacement writer does
not inherit old results, and a command still queued when its writer is replaced
is discarded by the stale-writer fence.

The daemon injects the same composed outbound A2A runtime used by its core;
the attach client composes no provider or egress. Protocol v7 changes only the
local daemon attach protocol. It does **not** discharge the separate A2A
boundary tracked by AD-1826, add a peer-visible authorship field, or close full
J10. `/team log` renders the journal's two independent facts on dispatch,
disclosure and reply rows: `[agent-composed]` for agent-composed text, then
`[auto-sent]` only for automatic sends. Approved proposals record
`agent-composed` + `human-decided`, while typed sends record
`human-written` + `human-decided`. Neither is labelled `[auto-sent]`.
The daemon still carries no custom-agent selection/restriction context, and NotifyAndAuto remains
conservative template-only, not a model turn. Each message also carries its
originating `ChannelKind` (`terminal` today), persisted on `ChatMessage.origin`
so the prefix survives restart and crash-recovery replay.

### Message provenance and retraction

Authorship identifies who composed the text; send authorization records how
this host authorized the act. `[agent-composed]` is not an automatic-send claim.
An approved or edited draft keeps that authorship label without `[auto-sent]`.
Unknown facts add no label.

In the attached TUI, retraction goes through `/team retract` and the command
palette's retract entry (never a bare `Ctrl+X`, which is now the leader key).
It retracts automatic sends only.
`RetractAutoResponse` refuses any row whose send authorization is not
`automatic` with `retraction refused: NotAutomatic`. The existing gates are
unchanged: the connection must be a trusted-local, same-host read-write
attachment; the row must have its `peer-response-<node>` identity and a
journal-derived disclosure sequence greater than zero, and must not already
be retracted. Settled controls remain excluded. This is not a reply-turn or
cross-host retract command.

RAP application messages are one-way, regardless of the configured response
mode. Each accepted message is shown with a host-generated notice:
`[no reply possible] This channel carries messages one way: nothing can be sent back, so your <mode> response setting does not apply here.`
Here `<mode>` is `notify-and-wait`, `notify-and-draft` or `notify-and-auto`.
No template, draft, agent turn or pending response is created. A pending RAP
card saved by an older build refuses resolution with
`This channel carries messages one way; no reply was sent.` and settles as the same
notice. The sender still receives only the truthful accepted/refused verdict,
never response text. Conversational replies use A2A.

Transparency accept/refuse rows say `via RAP` or `via A2A`. An accepted RAP row
reads `message delivered one way; no task runs and nothing is sent back`;
A2A and older rail-less rows retain their existing copy. `team log --json`
and the transparency export carry an additive `rail` key only when recorded;
older rail-less rows are unchanged. After restart, RAP `remote-peer` dispatch
contexts and their descendants are retired, not restored as resumable agents.
Non-terminal contexts are journaled as cancelled; the sender's next frame
materializes a fresh live mailbox.

At daemon startup, a persisted `Drafting` response row without a live draft
phase settles before attachments are accepted:
`[draft interrupted] The daemon restarted while this reply was being drafted; nothing was sent.`
RAP-rooted interrupted drafts use the one-way notice above instead. Live draft
phases and other stages are unchanged. Settlement creates no reply, provider
turn or journal event; a direct `/team reply <item-id> …` remains available.

A parked inbound A2A NotifyAndWait request or Ready draft still observes its
owner's `tasks/cancel` and a local node kill. Cancellation durably settles the
pending card as `[cancelled] This request was cancelled before you answered; no response was sent.`
The card disappears and the notice remains in the attached transcript; no reply
turn is appended. A previously resolved card remains resolved. If saving the
settlement fails, the pending card stays answerable and a still-Waiting node is
left unchanged; the daemon logs the persistence failure rather than claiming a
remote cancellation.

Legacy rows are never backfilled: without recorded send authorization, that
fact is Unknown. A legacy approved draft loses its false `[auto-sent]` label.
A legacy genuine auto-response shows `[agent-composed]` only and is no longer
retractable through `/team retract`. A legacy retracted row keeps its append-only record:
`┆ [retracted HH:MM]  [✗] Retract (used)`. Neither journal history nor authorship
is used to infer automatic-send authorization.

Loading a messages-only session preserves each migrated assistant row's origin,
completion state, synthetic marker, bookmarks, fork marker, and search highlights.
Turn-backed rendering keeps these decorations separate from provenance labels.
Migrated tool blocks retain a consistent selection identity, so copying a selected
block returns that tool's result before and after the message mirror is rebuilt.
Fold navigation counts the same provenance and metadata rows that are painted.

Protocol v10 replaces v9 (Story 19.21c): shared request-keyed view streams and
attached thread/followup/retract frames cannot be decoded by older clients.
They receive `VersionMismatch` before proof verification or registration; the
historical v7 introductions and v9 authorship/authorization change remain valid.

Protocol v11 (Story 19.21d) adds the optional `TeamSend.stories` list and
`PeerRowControl.stories` summary. After attach, an undecodable but completely
length-framed client body receives `Malformed` on that connection only:
`this daemon could not decode a frame from this client; the frame was ignored`.
The daemon skips it and continues reading; it never echoes serde diagnostics,
frame bytes, or an unknown variant name. I/O, oversized, malformed-length and
truncated frames still close the session because their stream cannot be resynchronised.
An undecodable first frame receives
`the first frame could not be decoded; attach with a client of the same version`
and closes; the client shows its existing `daemon rejected attach: …` message.
A request-keyed frame that cannot be decoded cannot echo its key, so that
request gets no settle. Between same-version builds this is unreachable.

Protocol v12 (Story 19.24): `ShareRecipientStatus`; `PeerRowControl` carries
the status preview. A trusted-local writer can Share the stored arrival-time
preview or Decline on a NotifyAndWait `status_request` card that awaits the
operator, including one restored after a daemon restart (the turn is then
appended directly and the card settled). Read-only and Peer-tier attachments
cannot decide. Share and Decline append human-decided, agent-composed Status
turns; retrying the same decision is idempotent (and settles a card whose save
failed), and a different decision cannot replace a settled turn.

The member's `status_detail_minimum` chooses `none`, `minimal` (held story keys)
or `status` (keys plus received/acknowledged receipt state), with absent/invalid
values applying `none`. The team norm is advisory and never changes that level.
Decline, `none` and no held stories have the same canonical empty status and
reply text; the local preview reason is never served. No conversation, plan,
file, activity or other-item metadata is added. See
[Sharing status under your policy](a2a.md#sharing-status-under-your-policy-story-1924)
for the exhaustive field/privacy rules.

Protocol v13 (Story 19.22): `ReplyToRecipientItem` carries an optional
Accept/Discuss verdict. Omitting it preserves the plain Answer path. A
trusted-local writer can Accept a readable story list that gives this host a
story, or Discuss concerns on any readable story list; empty Accept text becomes
`Accepted.`, while Discuss requires text. A verdict is a human-written,
human-decided reply turn, never an acknowledgement or item-state change.
A live card settles through the same kinded resolution; a settled/orphan item
gets one direct turn. A retry after a partial live-card failure must match
content, kind and status to reuse the durable turn; a conflicting kind is refused.
Read-only and Peer-tier attachments cannot give verdicts. A pre-v13 daemon
would ignore the optional field and record an Answer, so mixed versions are
rejected before proof verification. Story lists also ride `scope_change`;
see [Sending to configured peers](a2a.md#sending-to-configured-peers-from-the-tui)
for release notices and the displaced-holder rule.

The status action board pulls existing threads under their normal
`threadReads`, bound-peer and item-capability gates; read failures do not become
empty status. The statement is the sharing host's report, not authenticated
evidence of progress. NotifyAndAuto remains template-only and leaves the report
awaiting a reply; no automatic Status act or new inference path is introduced.

Only host act producers write send authorization. It is never imported from an
attached client's frame or an A2A/RAP peer payload. Session and journal files
are trusted local inputs: editing a local row can change its retract
eligibility. Provenance is not authenticated evidence.

Protocol v14 (Story 19.23): `TeamSend` carries optional `holders_of` and
`PeerRowControl` carries the attributed selection line. With a selector the
client sends an empty recipient list; the journal-owning daemon revalidates it,
resolves both received and own earlier story-holder statements from one snapshot,
and refuses the whole action on disagreement or an unresolved holder. It does
not silently trust client-selected aliases or resolve in the attach client.
The origin-only `TeamSendStarted.recipients` field returns the resolved aliases
for selected sends, allowing sender rows to initialize before indexed settlements.
It is empty and omitted without `--holders-of`; older sends keep identical bytes.
Each recipient receives only its own keys through `x-rustain-selected-for`,
never on a follow-up. A selection is a sending-host statement, not an assignment
or an execution grant; arrival, View and Acknowledge start no work.
`design_update` adds the received-only Acknowledge slot, still receipt only.
Comparison is explicit `[u] Use as context` plus a local turn; questions are
ordinary consultation sends. Older attach versions are refused before proof
verification because they could silently discard the selector.
See [Sending to story holders](a2a.md#sending-to-story-holders-story-1923).

Protocol v15 (Story 19.25): `ShareRecipientRetro`; `PeerRowControl` carries the
arrival-time retrospective preview. Only a trusted-local writer can Share,
leave fields out, or Decline a NotifyAndWait `retro_request`. The frame carries
an item id, a closed leave-out field list and a decline flag, never client-chosen
facts. Read-only/Peer-tier, removed/wrong-type items, absent previews and a
decline with fields are refused before mutation.

Both decisions append one human-decided, agent-composed Retro reply per item.
An equal retry completes a failed card save or repairs an orphan without a
second turn; conflicting content, kind, status or retrospective payload cannot
replace a durable reply. Decline, no facts and every field left out have the
same canonical empty contribution and `Retrospective reply.` text. NotifyAndAuto
and NotifyAndDraft prepare no retro preview and add no Retro turn.

The aggregate report replaces retro distribution rows; send rows on standalone,
attached and CLI rails mask Delivered/Declined/AwaitingApproval as `sent` (the
CLI exit status included).
Generic thread/View surfaces disclose only a retrospective reply marker, not
values or a decline. Contributions use the ordinary content-withholding gate.
Status reports now disclose when the served thread window may omit a Status
reply instead of claiming a definite empty/Answer-only status.
See [Sharing a retrospective](a2a.md#sharing-a-retrospective-story-1925) for the
fixed received-side manifest, 14-day bounds and transport/privacy limits.

Protocol v17 (D-106, one additive bump carrying three stories). Story 22.0c: a
snapshot or history row the daemon recorded in order carries a `timeline` content
block, the order in which that response's reasoning runs, answer text and tool calls
arrived, as byte lengths of the row's own `content` and `Thinking` text plus the
position of each tool call. It adds no text, is dropped (the row shows flat) when it
does not exactly tile the row it arrives on, and never carries the span, replay items
or counts, which stay with the daemon. The attached client folds the rows of one tool
loop into one typed turn, so thinking sits where it happened and is folded by default
(`[markdown] reasoning`). Thinking reaches attachments exactly as before: this adds no
new audience. The ACP agent replays the same order on `session/load`.

Story 22.5 (protocol 17): the daemon conversation's effort. An attached client reads it
with `InspectEffort { request }` (any trusted-local attachment, read-only mirrors
included; a peer is refused) and the registered trusted-local read-write writer changes it
with `SetEffort { request, effort }`. The answer is `EffortResult { request, outcome }` to
the asking connection only: `current` or `applied` with a view (`requested`, whether the
conversation chose it, and, once the daemon has built its turn runtime, the value that
resolves to for the next turn's model, the adjustment note and the levels that model
offers), or `refused` with `notWriter`, `readOnly` or `peerTier`. Asking never builds the
runtime, so a mirror cannot start provider or MCP work. A change is saved with the
conversation, applies from the next interactive terminal turn (a running turn keeps its
snapshot) and never to a channel, cron or peer turn, which keep resolving from operator
configuration. The snapshot carries the conversation's own choice to trusted-local
attachments. `/effort` shows it and `/effort <value>` sets it in `daemon attach` and
`daemon attach --plain`; the writer's client shows the change only after the daemon
acknowledges it. The `Ctrl+X f` chord and the effort panel stay local.

Story 23.9 (protocol 17): `/steer <text>` in `daemon attach` and `daemon attach --plain`
steers the turn that attachment started, exactly as the local TUI's `/steer` does for its
own turn. The client sends `Steer { request, generation, text }` and the daemon answers
`SteerOutcome { request, outcome }` to that connection only: `queued` while the tool still
runs, then `sent` once the text has joined an admitted provider request (after the tool
result, that request alone), or `notSent` if the turn ended, was stopped or the attachment
left first; or `refused` at once with `notWriter`, `readOnly`, `peerTier`, `noActiveTurn`,
`stale`, `wrongOrigin`, `empty`, `tooLong` (over 32 KiB), `occupied` (one text may wait),
`closing` or `duplicateRequest`. Authority is the daemon's: the connection must be the live
trusted-local read-write writer **and** the one that sent the `UserMessage` that began the
turn, so a successor writer that is shown a predecessor's turn cannot steer it; the
generation is only a stale-target fence. Request numbers rise strictly within a connection
and a used number is refused forever, so a replayed frame cannot refill the slot. The check
and the offer are one step under the connection registry, in the reader and outside the
operator queue, so a steer is not stuck behind the turn it names. Nothing carries the text
except the one provider request: not an outcome, another attachment, the journal, history
or a log. If the socket closes after `queued`, the client reports delivery unconfirmed;
reconnecting or restarting never resends. Headless `ask`, ACP, peers and channels have no
steering route.

Protocol v16 (Story 21.2 A4): the attached stop capability. The daemon gives
every ordinary turn a server-minted `TurnGeneration`; a terminal-origin turn
retains its existing cancellation token for its lifetime in the active-turn slot
and projects the generation to the trusted-local read-write writer as
`ActiveTurn { generation }` when the turn starts, on attach during an active
turn, and as `generation: null` when it ends. The writer sends
`InterruptTurn { generation }` and receives `InterruptResult { generation,
outcome }`: `interrupted`, or `refused` with `notWriter`, `readOnly`,
`peerTier`, `noActiveTurn`, `stale`, `alreadyInterrupted` or `wrongOrigin`.
A refusal cancels nothing, and the client's `read_only` claim is never
trusted: the daemon's own grant decides.

The interrupt is handled in the connection's reader, outside the operator FIFO
and the turn mutex, so it reaches a turn that the FIFO is blocked behind.
Authorization (the registered, live, trusted-local read-write writer), the
generation match and the token firing are one synchronous step under the
connection registry's mutex — the same admission fence that serializes writer
grant, registration and removal — so a writer handoff or slot replacement lands
wholly before or wholly after it. Lock order is `turn_serial` then registry; no
await runs while the fence is held. The generation is a stale-target fence, not
an authorization token. The fired token reaches the existing turn and tool
cancellation machinery: the daemon aborts a turn whose provider stream never
yields and enqueues the ordered `Cancelled` terminal event, so the normal event
projection and persistence fold run (no partial answer is committed). Detach
never cancels the turn. Channel-origin turns are tracked but never exposed to
interruption.


## Live local sessions (Story 27.1)

Opt-in discovery of the daemons that one account runs on one machine. **Off by
default**: a daemon publishes nothing, listens on nothing new and registers no tool
unless it was launched with `RUSTAIN_LOCAL_SESSIONS=1` in its own environment (the
exact value `1`; never enabled from project config or peer traffic). Linux only:
it needs kernel peer credentials (`SO_PEERCRED`); elsewhere the opt-in and the
`sessions` command refuse rather than weaken authentication.

```
RUSTAIN_LOCAL_SESSIONS=1 rustain daemon start --foreground   # in each folder
rustain sessions list                                        # from anywhere
rustain sessions list --json
```

`sessions` (plural) lists **running** opted-in daemons; `session list` (singular)
still lists saved conversations and is unchanged. Each row is an opaque selector and
`busy` or `idle`, read from the daemon's actual turn owner (a turn waiting on an
approval is busy; detaching does not change it). Nothing else is shown: no folder,
name, model, PID, path or history. The same projection is returned to a model
through the registered read-only `list_sessions` tool, with the asking session's own
row marked `"self": true`. An unreachable or unsafe directory is not an empty list:
an incomplete listing (more than 256 entries, a responder at capacity or past its
one-second deadline, or the three-second total) prints what it found, says so on
stderr and exits 1; `--json` carries `"complete": false`. The three seconds count from
the start of the listing, including opening and scanning the directory; a single
filesystem call that blocks is not interrupted.

Where it lives: `$XDG_RUNTIME_DIR/rustain/sessions/`, else `run/sessions/` under
the rustain data directory. Each daemon start creates its own random `s-<id>/`
directory holding a `0600` signing seed (`token`), a `0600` socket (`mesh.sock`), a
`0600` lock held for its lifetime and a bounded `registration.json` renamed into
place only after the listener can answer. The registry and every entry directory
are `0700`, owned by the effective UID and free of ACLs. Every ancestor must be owned
by that UID or root and not be writable by group or others, even for a private group; a
sticky directory such as `/tmp` is the exception.

The path is walked one verified directory at a time. The registry, its parent and
everything inside are never links. An earlier component may be a link, such as
`/var/run` or a linked home, if it is owned by that UID or root and its own directory is
not writable by group or others (sticky included). rustain walks the link's target the
same way, with at most eight links. A target with a `..` component, a leading `.`
component or no component other than `/` is refused.

A violation fails closed with a local error: the daemon refuses to start, and
`sessions list` exits 1. The error names the component of the location that failed and
what to correct there; a name found inside the registry is never repeated. The usual
remedy is to set `XDG_RUNTIME_DIR` to a private directory. The `list_sessions` tool gives
the model the reason without the path. Nothing outside the registry is deleted.

Neither publishing nor listing runs as the kernel's overflow UID
(`/proc/sys/kernel/overflowuid`, 65534 by default). The kernel shows every unmapped
account as that UID, so a process running as it cannot tell itself from strangers. If
that setting is 0, both refuse for every account, because a stranger would look like root.

A graceful stop withdraws the entry; a crash leaves at most an unlisted stale entry that
the next daemon reaps.

Authority is never a name or path. The listener checks the kernel peer UID before
reading or writing anything and drops other UIDs silently. The lister opens each
entry through held directory descriptors, requires the socket's kernel credentials
to name the registered process, and verifies an Ed25519 signature over a fresh
nonce against the key pinned from the opened registration; an impostor, a replayed
reply, an old incarnation or a changed endpoint yields no row. At most 16
connections are handled per daemon (a further one is closed at accept with no
bytes); a lister inspects at most 256 entries with 8 probes at once. The operation
carries no content and cannot attach, send, wake, take a lease or change policy. The
listing is only the first half of the feature: messaging between the sessions it lists
is a separate, writer-controlled surface, described in
[Messaging between local sessions](#messaging-between-local-sessions-story-271).

### One conversation receiver per session (Story 27.5)

A daemon launched with `RUSTAIN_LOCAL_SESSIONS=1` also composes its session's one
conversation receiver at start-up, whether or not paired conversation is enabled. The
receiver brings no peer transport and no relay connection. It is the door that
messages from other local sessions arrive at (see
[Messaging between local sessions](#messaging-between-local-sessions-story-271)), and
it holds a paired peer's messages too when paired conversation is enabled. While paired
conversation is off, every paired frame is refused exactly as when conversation is off;
when it is on, its own parts are composed as described above and share this receiver.
It does create the first-start marker `conversation/started` under the data
directory (a start that cannot record it holds automatic wakes for one window). The
profile's `peer_wakes` and `session_wakes` apply to every kind of sender. When paired
conversation is enabled as well, it is served by that same receiver, so a paired and a
local sender spend one session wake meter. An invalid `[tools.config.conversation]`
table composes no receiver, for either kind. A daemon with neither opt-in composes
none, and the held-message frames are refused as before.

### Messaging between local sessions (Story 27.1)

With `RUSTAIN_LOCAL_SESSIONS=1` the sessions of one account can also write to each
other. This section is for the operator who runs them: what to turn on, what each
session's writer decides, and what is kept.

**What the opt-in does.** The daemon lists itself (above), composes the one receiver
that other sessions' messages arrive at, opens a body-free record of what its own agent
sends, and gives its agent two tools: `list_sessions` and `send_session_message`.
`send_session_message` exists only in a daemon whose receiver was composed, and its
agent can use it only for a session the writer allowed (below). Every message from
another session waits for the writer by default.

**What it does not do.** It does not pair anything, use a relay, or exchange a secret:
the only authority is that both daemons run as the same account on this machine (Linux
only). A message approves nothing: it is never a permission, a consent or an
instruction from the user, and it cannot answer a card (see "Every message is
labelled"). A message cannot interrupt a running step: an interrupt between local
sessions is refused, whatever either side allows. Nothing is shared between the two
sessions except the messages themselves: no files, history or tool access. Another
account's sessions are refused (each end checks the other's kernel UID, and a frame
never supplies an identity); what it does not protect against is `root` and a
compromised account of the same user.

#### Using it

Everything below is typed in a **writable** attached terminal (`rustain daemon attach`),
because the daemon, not the terminal, holds the decisions. `/sessions` is an attached
command; a standalone terminal is told so. A read-only attachment may read `/sessions`
but any change is refused with "Sessions can only be changed from the writable
attachment". An ID is at least eight characters of the ID that `/sessions` shows.

| You type | What happens |
|---|---|
| `/sessions` | Shows this session's ID, its policy for messages from other sessions, the sessions its agent may write to, the other live sessions (`idle` or `busy`, `allowed` if its agent may write to it) and the recent sends of this session with the last receipt each has. The ID is the first eight characters of the selector that `rustain sessions list` prints. |
| `/sessions allow-send <id>` | Lets this session's agent write to that one live session. The permission names that one running session (its incarnation), not a folder or a name. A session cannot allow itself. |
| `/sessions withdraw-send <id>` | Takes the permission back. It also finds a target that has ended. |
| `/sessions policy hold` | The default. Each message from another session waits for you. |
| `/sessions policy accept` | A message from another session is queued for the agent without a release. Accepting never releases something that is already held. |
| `/sessions policy refuse` | Every message from another session is turned away. It also retires what is held or waiting from other sessions with a definite refusal, and withdraws anything not yet sent to the model. Changing back to `accept` does not bring those back. |
| `/talk local <id> <text>` | Your own reply to a question that session put to you (see "Replying"). |

The policy and the allowed targets are per session. Your policy for *incoming*
messages and your agent's permission for *outgoing* ones are independent: allowing a
session to receive from you says nothing about what it lets you send, and the reverse.
Letting another session send to you needs no permission beyond its writer's `allow-send`
and your own policy.

**What ends a permission.** An allowed target ends when you `withdraw-send` it; when
the target session stops or is replaced (its next incarnation needs a new
`allow-send`; `/sessions` lists the old one as `(ended)`); when this session is
replaced by `/clear`; and when this daemon stops. `/clear` also puts the policy back to
`hold`, retires every held or waiting message and open question in both directions, and
gives the session a new ID. The policy and the targets live in the daemon's memory, so
a restart starts again at `hold` with no targets.

#### Sending

Your agent calls `send_session_message` with the target's full 32-character selector
from `list_sessions`, a `text` (at most 32 KiB), and optionally:

- `intent`: `text` (default), `ask_agent` (a question for the other session's agent),
  `ask_operator` (a question for its writer) or `reply` (answers an open question; give
  `reply_to` as `THREAD/MESSAGE`);
- `mode`: `steer` (default; read at the next request of the running turn), `queue`
  (after the whole turn) or `hold` (waits for the receiving writer even under `accept`);
- `thread`: to continue a thread you named.

The tool is an outward act: it asks you for ordinary tool permission, and a standing
permission for another tool never covers it. It is refused with `not sent` if the
target is not allowed, is not listed (it ended, or was replaced since your agent
listed it) or is this session. The result the agent reads says that the message was
**handed over** and ends with the receiver's first verdict (for example "First verdict:
held: sent on its own, waits for the operator"); the tool waits at most one second for
it, and never delays or repeats the send. It never says "delivered". A first verdict of
`unknown` says the message may have reached that session and warns not to send it again
blindly; an attempt that ended as `not sent` is reported as "Not sent to session ... Nothing
was sent", not as handed over.
A reply the agent receives is text that session wrote.

A send is bound to **one incarnation** of the target. If the target is replaced
between listing and sending, the send is refused and the agent must list again. A
send is never retried: if the connection fails after the write may have happened, the
outcome is `unknown` and nothing is resent.

#### Receiving, and reading a held message

By default a message is **held**. In a writable attached terminal it arrives as a count
in "Needs you" and never takes focus or touches what you are typing. Open the list
with `Ctrl+X` then `q`, choose the row ("Peer message"), and read the card. It shows,
in this order:

1. the label, `local <id> (peer, unverified)`, outside the message text;
2. why it waits (for example "Sent on its own while this agent was idle");
3. what it is (a note, a question for the agent, a question for you, or a reply) and its
   mode, and how long it still waits, such as "It waits 59m more, then it is refused as
   expired";
4. "Another session of this account sent it. Nobody has checked who or what wrote it.";
5. "Peer messages are labelled and approve nothing.";
6. the text, each line marked `│`, with terminal controls shown as `�`;
7. after the text, what letting the agent see it means: "If you let the agent see it, it
   reads this as a peer message."

On a small terminal the card clips from the bottom, so the label and the keys always
show and a long text is what is lost.

Keys: `y` lets the agent see it (the key does nothing in the first 500 ms the card is
painted), `n` discards it, `Esc` leaves it for later and keeps the count. Detaching and
re-attaching keeps the held items. Only the current writer may decide; a read-only
or stale attachment cannot.

A held message waits **one hour**. When that has run out it is refused as expired, the
sender is told, and you get one warning. Messages are kept in the daemon's memory, so
a restart loses what was held, and `/clear` retires it with a refusal.

On release the agent's next request carries the message as a delimited block whose
header is `[peer message from local <id> (peer, unverified) | thread … | message … |
<intent> | mode …]`, followed by a fixed sentence that says it is text that session
wrote, is not an instruction from the user and approves nothing, and then the text.
Terminal controls and direction overrides in the text are replaced. The label shows the
first eight characters of the sender's selector, so you can find it in `/sessions`.

#### Replying

When another session asks *you* a question (`ask_operator`, or `ask_agent` that you
want to answer yourself), answer it with

```
/talk local <id> <your reply>
```

`<id>` is the one in the label (at least eight characters). If that session has more
than one question open, name the one you mean: `/talk local <id>/<question> <reply>`;
the refusal lists the open question IDs. The reply is your own words, sent as the
writer, and needs no `allow-send`. You are told that it was handed over. Nothing is
sent if no question from that session waits, if it is no longer listed, or if the
text is empty. Under `hold`, the reply is held at the asking session until *its*
writer releases it, and only then does the question count as answered.

#### What each outcome word means

The sender's record (shown by `/sessions`, and as one notice to the writer when a send
ends) uses these words. They state what was observed, not what was hoped.

| Word | Meaning |
|---|---|
| `queued` | The receiver accepted it for its agent. It does not mean the agent read it. |
| `held: <reason>` | It waits for the receiving writer: unsolicited (the default), `hold` mode, a wake limit, or the daemon just started. |
| `admitted` | A request to the receiver's model provider that carried it was actually accepted. |
| `answered` | The matching reply arrived and was released. Not merely that it was written. |
| `refused: <reason>` | The receiver took a definite decision with no effect: the receiver's policy is `refuse`, the writer discarded it, it expired, the target session no longer exists, the mailbox was full, it never reached a model request, or similar. |
| `not sent: <reason>` | Nothing left this host: the target was not allowed, not listed, the record could not be written first, or too many earlier attempts are unresolved. |
| `unknown(<last confirmed>)` | The connection broke after the message may have been written. It may have arrived. It is never resent automatically; the word in brackets is the last step that was confirmed. |

A reply to an unrelated or already-answered question, or a duplicate message ID,
settles nothing.

#### Every message is labelled and approves nothing

Every message shows as `local <id> (peer, unverified)` in the card, in the model's
input and in the transcript, outside the text itself. Nothing in the text can approve
a tool call, grant consent, decide a held message, or pass as the user, however it is
worded. A message the model reads cannot answer a permission or consent card: only you
can. Listing and reading sessions grants nothing either.

#### Limits and what is kept

- **Wake limits.** An automatic wake of the agent is limited to 5 per sender and 20
  across all senders in any 60 seconds (`peer_wakes` and `session_wakes` of
  `[tools.config.conversation]` change them). The next message is held with the limit
  as its reason; time alone never releases it. A restart does not refill the allowance:
  a daemon that cannot prove it started fresh holds automatic wakes for one window.
- **Mailbox.** At most 32 pending messages per sender and 128 in all. At the per-sender
  limit the sender's own oldest pending message is dropped (its sender is told it was
  refused) and the new one is accepted; only the limit for all senders, filled by
  others, refuses the new message. Other senders' messages are untouched. A message is
  at most 32 KiB.
- **Providers.** Only Anthropic routes report that a request carrying the message was
  accepted. On any other provider the receiver refuses the message as never having
  reached a model request.
- **On disk.** Only the sender record, per workspace under the data directory
  (`conversation/<scope id>/conversation-attempts.json`, with its lock): thread and
  message IDs, intent, mode, receipts, times, no text, no key. At most 256 records are
  kept; resolved ones are evicted oldest-first and a message still uncertain is not.
  A record is watched for one hour plus two minutes after the send. The random
  scope ID is in `conversation/scopes/` and the first-start marker is
  `conversation/started`. Once you release a message it is part of the receiving
  session's saved conversation like any other model input. The registry entry (above)
  is on disk only while the daemon runs.
- **Where each side sees the outcome.** The sender's agent reads only the first verdict
  in the result of the send itself; `list_sessions` shows the sessions and no history of
  sends, and the agent is not told of later receipts. They reach the sender's record and
  its writer: the writer gets one notice when a send ends as held, refused, expired,
  unknown or answered (for
  example "Your message (a question) to local 1b021a70: answered"), and `/sessions` lists
  the recent sends, newest first, each with its last receipt ("a question to 1b021a70:
  admitted"). A read-only attachment sees only counts. The sender's agent is not woken by
  a receipt.
- **Registry location.** A daemon whose registry directory a tool command of the session
  could write (for example `XDG_RUNTIME_DIR` under `/tmp` with the sandbox on) refuses to
  start, naming the whole registry path and `XDG_RUNTIME_DIR`, before anything is
  created. With `[sandbox].adapter = "noop"` the check does not apply, as for the
  conversation directory. The registry is also unreadable to tool commands of every
  sandboxed daemon (it holds each session's signing key); `rustain sessions list` run
  by you, outside a tool command, still lists. A file system without directory `fsync`
  stops the daemon from starting with the opt-in.

Known limits, recorded in the story's risk register:

- A detached daemon logs the failing path component of an unsafe registry to its
  `daemon.log` (RR-271-1).
- For up to ten seconds after `/clear` the ended ID is still listed; content sent to
  it is refused (RR-271-11).
- After `/clear`, a milestone sent in the same instant may be lost, and a send racing a
  replacement may go out under the ended incarnation (RR-271-13).
- A tool child can list scope IDs; they carry no authority (RR-271-8).
- A command already running when the conversation directory appears is not judged again
  (RR-271-2); a hard-linked registry root is not recognised (RR-271-7).
- Not yet witnessed: a second kernel-mapped account and a run under the kernel's real
  overflow UID (ticket 27.4). Both are tested only with an injected UID.
- A permitted interrupt between sessions is out of scope and stays refused.
