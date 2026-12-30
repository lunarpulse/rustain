# Rustain

> A composable AI agent platform in the terminal — one binary that adapts
> to whatever you need it to be.

[![License](https://img.shields.io/badge/license-MIT-blue.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-edition_2024-orange.svg)](Cargo.toml)
[![Status](https://img.shields.io/badge/status-v1.0.2-green.svg)](#project-status--roadmap)

Rustain is a standalone Rust terminal application. By default it's an AI coding
agent — streaming responses, tool execution, collapsible content blocks,
vim-style navigation, all terminal-native. Underneath, a hexagonal port
architecture lets the same binary act as a personal assistant, a DevOps monitor,
or any custom role — by switching a profile.

No vendor lock-in. Four LLM providers (Anthropic, OpenAI, Google, OpenRouter).
Three open interop standards (Agent Skills, MCP, A2A). 27 port traits. 137k
lines of Rust. One binary.

---

## Table of contents

- [Why Rustain exists](#why-rustain-exists)
- [The big idea](#the-big-idea)
- [Architecture at a glance](#architecture-at-a-glance)
- [Pick your door](#pick-your-door)
  - [Run Rustain](#-run-rustain)
  - [Installing a release](#installing-a-release)
  - [Installing on macOS](#installing-on-macos)
  - [Develop Rustain](#-develop-rustain)
  - [Understand Rustain](#-understand-rustain)
- [Repository layout](#repository-layout)
- [Feature highlights](#feature-highlights)
- [Sandbox](#sandbox)
- [Profile system](#profile-system)
- [Four-layer extensibility](#four-layer-extensibility)
- [Project status & roadmap](#project-status--roadmap)
- [Contributing](#contributing)
- [License](#license)

---

## Why Rustain exists

The 2026 agent landscape is a fragmented archipelago. Every tool picks a lane
and stays there:

| Approach | Example | What it costs you |
|---|---|---|
| **Vendor-locked** | Claude Code, Cursor | One model provider, one role (coding). Rich UX but no composability. |
| **Multi-provider, thin UI** | Aider | Model freedom, but a minimal interface and no plugin architecture. |
| **Plugin-rich, loose contracts** | OpenClaw | Extensible, but TypeScript-only with runtime type confusion. |
| **IDE-embedded** | Claudian (Obsidian), Copilot | Locked to the host app. Can't run headless, can't serve as a network agent. |

The shared failure: **identity is hardcoded.** A coding agent is always a coding
agent. A personal assistant is always a personal assistant. If you want both, you
install two tools.

Rustain answers differently: **identity is composed from ports.** The same binary
with a different profile file becomes a different agent — different persona,
different memory strategy, different tools, different channels — without
recompiling.

## The big idea

Rustain separates **what an agent is** (ports and profiles) from **what an agent
can do** (tools, skills, protocols).

- **27 port traits** define the behavioral dimensions: persona, memory, session,
  tools, channels, scheduler, context, security, approval, clipboard, and more.
  Each port is a Rust trait. Adapters implement ports. Profiles compose adapters
  into agent roles.
- **Three open standards** define external reach: Agent Skills (knowledge), MCP
  (tools), A2A (agent-to-agent delegation). All governed by one unified
  permission system.
- **Profiles are TOML files, not code.** `coding` is the default. Switch to
  `personal-assistant` for daily-log memory; its preview uses terminal and no
  scheduler. A custom non-preview profile can select daemon-only Telegram and
  cron. See [daemon setup](docs/daemon.md#telegram-channel-setup-story-123).
- **Runtime swapping** lets you change identity mid-session. Hot swap (instant:
  persona, tools, context), warm swap (brief pause: memory, session), cold swap
  (agent loop restart: channels, scheduler). The TUI stays responsive throughout.

## Architecture at a glance

Hexagonal architecture with strict dependency rules:

```
┌──────────────────────────────────────────────────────────────┐
│                        main.rs                               │
│              (composition root — only file                    │
│               naming concrete adapter types)                  │
└──────────────┬───────────────────────────────┬───────────────┘
               │                               │
    ┌──────────▼──────────┐         ┌──────────▼──────────┐
    │      adapters/      │         │   infrastructure/   │
    │                     │         │                     │
    │  tui/ (ratatui)     │         │  runtime/           │
    │  cli/ (clap)        │         │    event_loop.rs    │
    │  anthropic/         │         │    app_state.rs     │
    │  openai/            │         │    agent_core.rs    │
    │  ollama/            │         │  startup.rs         │
    │  mcp/               │         │  config.rs          │
    │  channel/           │         │  logging.rs         │
    │  daemon/            │         │  signals.rs         │
    │  vector_search/     │         │  paths.rs           │
    │  scheduler/         │         └─────────────────────┘
    │  ...40+ adapters    │
    └──────────┬──────────┘
               │ imports from
    ┌──────────▼──────────┐
    │      domain/        │
    │                     │
    │  models/            │  ← Pure types, enums, structs
    │  ports/             │  ← 27 trait definitions
    │  services/          │  ← Pure functions (tool FSM, frontmatter)
    │  events.rs          │  ← AppEvent, DomainInputEvent
    │  errors.rs          │  ← DomainError hierarchy
    │                     │
    │  NO I/O imports     │
    └─────────────────────┘
```

**Dependency rule:** `domain/` imports nothing from `adapters/` or
`infrastructure/`. Adapters and infrastructure import from `domain/` only.
`main.rs` is the sole file that names concrete types.

The runtime is a four-branch `tokio::select!` event loop processing a unified
`AppEvent` channel. Startup targets < 20ms to first frame render.

## Pick your door

### ▶️ Run Rustain

**Prerequisites:** Rust toolchain (edition 2024), an LLM API key.

```sh
# Build and run
cargo build --release
cargo run --release

# Or with a specific provider
ANTHROPIC_API_KEY=sk-... cargo run --release
OPENROUTER_API_KEY=sk-... cargo run --release
```

First-run creates `~/.rustain/` for configuration, logs, and session data. No
config files required for the basic flow — just an API key in the environment
or stored via `rustain auth login <provider>`.

**As a daemon** (personal assistant mode):

```sh
rustain daemon start       # start background daemon
rustain daemon attach      # connect TUI to running daemon
rustain daemon status      # check daemon state
rustain daemon stop        # shut down
```

Daemon mode enables always-on channels and scheduled tasks across TUI sessions.
Telegram and cron ship in release assets from v0.5.0, Slack from v0.6.0. Systemd and launchd
service templates are in `dist/`.

**Authentication** (credential management):

```sh
rustain auth login anthropic   # store API key (masked entry + validation)
rustain auth login openai      # store OpenAI key
rustain auth status            # show configured providers, source, validation time
rustain auth status --json     # scriptable status envelope
rustain auth list              # list all providers, auth methods, signup URLs
rustain auth list --json       # structured provider catalog
rustain auth accounts openai   # stored accounts, the active one, what serves
rustain auth use openai --id 1 # make stored account #1 active
rustain auth logout openai --id 2  # remove one stored account
```

Env vars still win over `~/.rustain/auth.json`; `auth status` reports that
winning source without probing the network. `auth list` shows the full provider
catalog including unconfigured and keyless providers.

**Sessions** (conversation history):

```sh
rustain session list              # show saved sessions in current workspace
rustain session list --json       # structured output for scripts
rustain session list --all        # merge sessions across registered workspaces
rustain session work-record <id>  # the durable per-task record of what the agent did
rustain session work-record export <id> --task T --output F  # one ended task, signed by this node
rustain session work-record verify F --expect-peer PEER      # check such a file offline
rustain session list --all --json # same, with absolute workspace addresses

rustain session delete <id>       # delete by exact id or unique prefix
rustain session delete <id> --force --dry-run
rustain session delete --all      # delete all sessions in this workspace
rustain session delete --all-workspaces --force --dry-run
```

`rustain sessions list [--json]` (plural) is different: it lists the **running**
daemons of your account that were started with `RUSTAIN_LOCAL_SESSIONS=1`, as an
opaque selector and `busy` or `idle`. Off by default, Linux only. With the same opt-in
the sessions can message each other, under the receiving writer's control: `/sessions`,
`/sessions allow-send <id>`, `/sessions policy accept|hold|refuse` and `/talk local
<id> <text>` in an attached terminal. See
[`docs/daemon.md`](docs/daemon.md#live-local-sessions-story-271) and
[messaging between local sessions](docs/daemon.md#messaging-between-local-sessions-story-271).

`session delete` is the first destructive CLI operation: it removes sessions
permanently with no trash/undo. It deletes by stable `id` only; the positional
`#` index from `list` is not accepted. The command is interactive by default;
use `--force` for scripts and `--dry-run` to preview what would be removed. An
in-use guard refuses to delete a session held by a running daemon (name and pid
are shown); `--force` skips prompts but does **not** bypass a confirmed holder.
For a guaranteed deletion, stop the daemon first with `rustain daemon stop`.

Sessions are stored per workspace in Rustain's external data directory
(`~/.rustain/session-stores/` by default). If upgrading from `.claude/sessions`,
stop all writers and run `rustain session upgrade-store --ack-offline` in the
workspace. `session list --all` uses a separate workspace hint registry. The
`*` marker in the human table indicates the
session that a bare `rustain` command resumes by default (most recent in the
current workspace). The `id` column is the stable address; use it with
`rustain session delete <id>` instead of positional indexes. In JSON, every row
carries an always-present absolute `workspace` field.

For full semantics, guards, exit codes, and bulk-delete behavior see
[`docs/sessions.md`](docs/sessions.md).

### Installing a release

Release assets exist for Linux x86_64 and macOS (Apple silicon and Intel).
Releases after 0.4.1 also publish an installer script, `install.sh`:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/lunarpulse/rustain/releases/latest/download/install.sh | sh
```

It downloads the asset for your platform with `SHA256SUMS` and
`SHA256SUMS.minisig`, checks the minisign signature of `SHA256SUMS` when
`minisign` is installed (and says plainly when it is not), checks the asset's
SHA-256 and only then installs it as `~/.local/bin/rustain`. It never uses
`sudo`, never edits shell startup files and refuses to run as root. To install
another release, set `VERSION` (for example `… | VERSION=0.4.0 sh`). To read
the script first, download it with `-O` instead of `| sh`; it is listed in the
release's signed `SHA256SUMS`. Update an installed rustain with
`rustain update`.

### Installing on macOS

The macOS release assets are best-effort (P1) builds that are not signed with
an Apple Developer ID and not notarized by Apple, so macOS can refuse to open a
copy downloaded with a web browser. Download, verify and install them with the
steps in [Installing rustain on macOS](docs/install-macos.md), which also
covers browser downloads, company-managed Macs, building from source and
diagnostics.

### 🛠️ Develop Rustain

```sh
cargo build                # debug build
cargo check                # type check (fastest feedback)
cargo test                 # run the test suite (~255 test files)
cargo clippy               # lint
cargo fmt                  # format

# Feature-gated builds
cargo build --no-default-features --features anthropic     # minimal
cargo build --features telegram,cron,slack                 # daemon channels and scheduler
cargo build --features vector-search                       # with local embeddings
cargo build --features a2a,p2p                             # federation from source
```

A2A and P2P are off by default for `cargo install`. **Published release assets up to and including `v0.1.3` do not contain them; `v0.2.0` and later do** — source builds need `--features a2a,p2p`. `rustain --version` lists the protocols and features compiled into the binary. See [`docs/a2a.md`](docs/a2a.md) and [`docs/p2p.md`](docs/p2p.md).
Release assets from v0.5.0 also include `telegram,cron`, and from v0.6.0 `slack`; source builds
must enable them. These adapters run under the daemon; local sessions use no-ops
with a notice.

### TUI peer-send quick start

For the headless twin, start a daemon in the configured workspace and run `rustain team send [--type <type>] [--subject <label>] [--stories <key>[=<alias>],…] <peer-id>[,<peer-id>…] <text…>`. It needs the daemon's free writer slot; flags precede peers and everything after peers is message text. See [the CLI send guide](docs/a2a.md#rustain-team-send).

1. Build the feature: `cargo build --features a2a`.
2. Configure a roster ID and URL in `.rustain/a2a.json`, for example `"reviewer": {"url": "http://127.0.0.1:8080"}` (the recipient started in the next step).
3. Start the recipient first; if it is rustain, use `rustain --serve-a2a=127.0.0.1:8080 daemon start`.
4. Start rustain in the configured workspace; peers are discovered at startup. ⚠ Discovery runs once at boot — a peer that is down when you start may be refused until you restart with it up (on-demand refresh is deferred; see `docs/a2a.md`).
5. In the TUI, run `/team send reviewer review this patch`; inspect delivery with `/team log`.

**Default features:** `anthropic`, `openai`, `ollama`, `clipboard`, `mcp`,
`meta-search`, `models-dev`, `sandbox` (Landlock on Linux; see [Sandbox](#sandbox)).

The test suite includes 96 conformance tests that enforce architectural
invariants (dependency rules, lock policies, namespace conventions, port
contracts). The `ci.yml` lanes name the targets they run, so a conformance
file is only a guard once a lane lists it — see the Check job's explicit
enumeration. They are the primary guard against architectural drift.

**Tracing:** logs route to `~/.rustain/rustain.log` (10MB rolling rotation)
because stdout is owned by the ratatui terminal. Set `RUST_LOG=debug` for
verbose output.

### The J10 scene (eight scripted personas, one host)

Try the control centre and a server agent on one machine, with recorded model replies and nothing of your own touched: `rustain try` (Linux, `relay-server,p2p` build); see [`docs/try-it-pack.md`](docs/try-it-pack.md).

A recorded end-to-end team scene — seven acts and a Resolution across eight real daemons and attached terminals driven by one operator, with a local scripted model — is checked in as a receipt under [`tests_tui/journeys/j10/receipts/`](tests_tui/journeys/j10/receipts/) (the canonical receipt is [`19-26-80x24-20261219T181440917841Z-6189224c3fc84c779ec696525123042c/`](tests_tui/journeys/j10/receipts/19-26-80x24-20261219T181440917841Z-6189224c3fc84c779ec696525123042c/); any later `19-26-80x24-*` directory is a recapture, not the canonical result; open its `index.json` for the per-beat witnesses and the `verdict.unsupported` limits). Replay it with `tests_tui/test_story_19_26_j10_scene.py` against a `--features a2a` build and verify a receipt with `python3 tests_tui/j10_scene_capture.py check <receipt>`; the driver is [`tests_tui/j10_scene_capture.py`](tests_tui/j10_scene_capture.py). It is single-host, trusted-relay evidence for eight scripted personas — not eight independent operators, a two-machine deployment, production security or live-model fidelity. The capture identifies its debug binary by `binary.sha256` and records `binary.checkout_revision` separately. No build revision is attested or claimed. The step-by-step replay, prerequisites and variant status are in the workspace guide `docs/running-multi-node-rustain.md` (outer workspace repository), Part 4 — “the J10 scene”.

### 📚 Understand Rustain

- **Architecture** — hexagonal ports, adapter composition, event loop:
  [`docs/`](docs/) and [`CLAUDE.md`](CLAUDE.md)
- **Profiles** — named adapter compositions, built-in profiles, schema:
  [`docs/profiles.md`](docs/profiles.md) and [`profiles/`](profiles/)
- **Adapter composition** — per-port factory dispatch pattern:
  [`docs/adapter-composition.md`](docs/adapter-composition.md)
- **MCP integration** — client adapter, server management:
  [`docs/mcp.md`](docs/mcp.md)
- **Daemon mode** — lifecycle, supervision, crash recovery:
  [`docs/daemon.md`](docs/daemon.md)
- **Configuration** — layered config, provider setup:
  [`docs/configuration.md`](docs/configuration.md)
- **Session management** — listing, deleting, in-use guard, exit codes:
  [`docs/sessions.md`](docs/sessions.md)
- **Testing** — strategy, conformance tests, E2E harness:
  [`TESTING.md`](TESTING.md)
- **Planning artifacts** — PRD, architecture, epics, sprint status:
  [`prd.md`](prd.md) (local copy)

## Repository layout

```
rustain/
├── src/
│   ├── main.rs                 # composition root
│   ├── lib.rs                  # lib re-export for integration tests
│   ├── domain/                 # pure domain — NO I/O crate imports
│   │   ├── models/             # types, enums, structs
│   │   ├── ports/              # 27 port trait definitions
│   │   ├── services/           # pure functions (tool FSM, frontmatter parser)
│   │   ├── events.rs           # unified event types
│   │   └── errors.rs           # domain error hierarchy
│   ├── adapters/               # 40+ adapter implementations
│   │   ├── tui/                # ratatui + crossterm terminal UI
│   │   ├── anthropic/          # Anthropic SSE streaming provider
│   │   ├── openai/             # OpenAI-compatible provider
│   │   ├── ollama/             # Local model provider
│   │   ├── mcp/                # MCP client adapter
│   │   ├── channel/            # Telegram, socket channels
│   │   ├── daemon/             # daemon lifecycle, crash recovery
│   │   ├── vector_search/      # fastembed + cosine similarity
│   │   ├── scheduler/          # cron task scheduling
│   │   └── ...                 # memory, skills, security, sandbox, etc.
│   └── infrastructure/         # OS/runtime concerns
│       ├── runtime/            # tokio event loop, app state, agent core
│       ├── startup.rs          # ordered startup (< 20ms to first frame)
│       ├── config.rs           # layered configuration loader
│       └── signals.rs          # panic hook + signal handlers
├── tests/                      # 255 test files inc. 96 conformance tests
├── profiles/                   # built-in profile definitions (TOML)
│   ├── base.toml
│   ├── coding.toml
│   └── personal-assistant.toml
├── docs/                       # architecture, adapter composition, MCP, profiles
├── dist/                       # systemd + launchd service templates
└── Cargo.toml                  # edition 2024, MIT license
```

## Feature highlights

**Terminal UI** — ratatui 0.30 + crossterm 0.29. Multi-tab streaming chat,
read-only tool headers with a local tool inspector, vim-style navigation (`j`/`k`/`i`), command palette,
@-mention autocomplete, context meter with cache breakdown, plan mode overlay.
Long fenced code is capped on the Stage; focus a code block or table and press
`[Enter] Inspect` to open it in a block viewer (columns, line numbers, wrap,
rendered or source, copy of the exact source).
Text is laid out by terminal cells and grapheme clusters, not bytes or code
points: CJK text, emoji sequences (such as ZWJ families) and combining marks
wrap, clip, pad and edit as whole glyphs, and the composer's height, caret and
scrolling follow the same wrapped rows. Agent markdown renders as CommonMark
(nested lists, quotes, headings, literal HTML and escapes, code whitespace,
soft breaks as spaces) through one pipeline whose height always equals its
painted rows, and your own messages are shown exactly as typed. The supported
terminal floor is unchanged (60×16). Notices appear as short toasts that expire on their own
(errors within 60 s) and stay reviewable in the Notification Log
(`Ctrl+X n`, `/notifications`); a `Log !N` badge counts warnings and errors you
have not looked at yet. Prompts that need an answer wait in the Needs-you queue;
an automatically raised decision never steals the keyboard while you type.
`Ctrl+X q` opens the list (`Needs you (N)` in the status row), where you can
select a decision and open its frame. `Esc` defers it without deciding.

**Mission Control** (`Ctrl+X` then a tab key) is one window with a tab row over every
terminal size from 60×16: `Ctrl+X s` Agents, `t` Tasks, `l` Messages (the A2A log, both
local and attached sessions), `r` Room (also `/room`), `e` Artifacts; `Left`/`Right` switch
tabs, `j`/`k`, `Ctrl+D`/`Ctrl+U`, `PgUp`/`PgDn`, `g`/`G` scroll, `/` filters a list tab and
`Esc` goes back to exactly where you were. `Enter` on an agent, task or artifact row opens
its own window (transcript, task detail, artifact body; `c` copies the original). Attached
sessions show Messages only and answer the other keys with one remedy. The Room is read-only
replay ("as of" the last read, never live) and is re-checked once a second only while it is
the window you are looking at. History (`Ctrl+X h`), Adapters (`Ctrl+X a`) and Usage
(`Ctrl+X u`) are windows of the same kind; there is no sidebar and no density setting. On
terminals at least 120 columns wide `Ctrl+X w` toggles a read-only monitor column that paints
the current Mission Control tab beside the Stage (never a focus or key target). The generated
key tables are in `docs/keyboard.md`. Terminal supervisors such as herdr can read the session's state
(working, blocked on you, done) from the terminal itself; see `docs/terminal-status.md`.

One muted **mission strip** row sits directly above the status row at every terminal size, in
local and attached sessions: `Agents 1/3 · Tasks 4/7 · Decisions 2` (running of total subagents,
finished of total tasks in the active conversation's plan, decisions waiting; `A 1/3 · T 4/7 · D 2`
on narrow terminals, a read-only mirror shows `Writer decisions N`, and an attached session shows
decisions only). Parts that do not apply are left out; when nothing applies it shows the key hint
that opens Mission Control (`^X s`, attached `^X l`). It has no focus and no keys, never sits
under a window or toast, and gives its row back to the Stage when keeping it would leave the
Stage under five rows (a long draft at 60×16).

**Tour.** `/tour` starts a two-minute walk through the five things you actually do: send a
message, inspect a tool call, answer a decision, open Mission Control (or the command palette)
and open help. Each card names the real key, and a step finishes only when you really do it;
`n` skips a step and `Esc` leaves. A team can have the tour offered on each launch until it
is finished (`[onboarding] offer_tour = true`, see `docs/configuration.md`).

Local sessions and `rustain daemon attach` share the composer, caret editing
(`Ctrl+A/E/K`, arrows and paste), transcript view state and window compositor.
Read-only attachments start in Input for local slash commands; ordinary text
still cannot start a model turn. Help, the palette, notifications and quit
confirmation share one keyboard-owning stack: `Esc` or `Ctrl+C` backs out one
window, and cancelling `Ctrl+Q` returns to the exact interrupted window.
Search `Esc` restores the pre-search position; Enter in navigation keeps the
match. `/` filters Help and the Notification Log without moving the transcript.
Windows leave the status row visible, fully covered `team-log` rows are not
counted as presented, and all input is inert below the 60×16 terminal floor.
Co-pending prompts retain their payloads, but only the keyboard owner paints
answer keys. Streaming indicators do not mark overwritten log rows as read.
Attached pending sends keep the draft's tail and caret visible; implicit resume
following preserves scroll intent, while an explicit bottom jump resets it.

In local Chat, `▸` marks the focused tool header; `[Enter] Inspect` appears only
when the complete hint fits. `Tab` cycles calls in its expanded multi-tool turn
(including when no turn was focused), bringing an off-screen header into view.
`Enter` opens Output, Input, Raw and, for a successful Edit/Write, Diff; `[`/`]`
step within the same turn without moving Stage focus. Inspector `/` edits a
case-insensitive logical-line search; Enter commits it and `n`/`N` move between
matches. While editing, `Esc` clears the search; after accepting, reopen `/`
before `Esc` to clear it, or press `Esc` directly to close the inspector.
Wrap defaults on; `w` toggles clipping with `→` on overflowing rows, keeping the
top logical line anchored. `c` copies the active tab's original source, not its
sanitized display or wrap markers (the live tail while Output is running).
Copies up to and including 8 MiB of UTF-8 source are exact; larger sources are
refused with `Could not copy to the clipboard.`, never silently truncated. Empty source reports
`Nothing to copy`. Display sanitization removes terminal/bidi controls, not
secrets: tool arguments and results can contain sensitive data, and exact copy
preserves it. Copy confirmation remains in Notifications (`Ctrl+X n`), even
when the opaque inspector covers its toast; `Esc` returns to the sheet.
The tool inspector and its Stage hint are unavailable in attached sessions.

**Tool execution** — seven-state FSM per tool call (`Validating → Scheduled →
AwaitingApproval → Executing → Success/Error/Cancelled`). Parallel batching for
safe tools, sequential fallback otherwise. Per-call cancellation tokens.

**Capability Provider Architecture** — protocol-agnostic extensibility. All
interop protocols implement one trait (`CapabilityProvider`: discover, register,
invoke, render). Adding a new protocol = implement one trait, call
`registry.register()`.

**Persistent memory** — project-scoped memory, daily logs, long-term memory with
hybrid retrieval (BM25 + vector cosine via fastembed, RRF fusion with
time-decay). Context assembly with windowing (turn grouping + relevance-weighted
LRU trim).

**Daemon mode** — background operation with systemd/launchd supervision, crash
recovery (latest-only crash journal + capped logs), multi-client attach via Unix
socket, foreground detection with boot-id veto and process nonce verification.

**Session management** — list sessions per workspace or across all registered
workspaces; delete by stable id with an in-use daemon guard, typed-count
confirmation for bulk deletes, `--dry-run`, and a versioned `--json` envelope.

## Sandbox

On Linux, every command the agent runs through the Bash tool, and everything that
command starts, is confined by the kernel (Landlock, ABI 3 or later: Linux 6.2+).
The rustain process itself is not confined.

**What a confined command may do**, in every permission mode, YOLO included (YOLO
removes prompts, not the bound):

- read any file you can read, except rustain's credential store
  (`~/.rustain/auth.json`) and the paths in `[sandbox].deny_read`;
- create, write, rename, truncate and delete only inside the writable set: the
  workspace, `/tmp`, `$TMPDIR`, `/dev/shm`, the device files (`/dev/null`, …), the
  toolchain caches (`~/.cache` or `$XDG_CACHE_HOME`, the cargo `registry`, `git` and
  `.package-cache` directories, `~/.npm`) and `[sandbox].writable_roots`;
- open TCP connections, unless `[sandbox].network = false` (Landlock ABI 4+, Linux
  6.7+);
- not gain privileges: `sudo` and other setuid programs fail;
- not reach the terminal: each command runs in its own session with no
  controlling terminal, and from Landlock ABI 5 (Linux 6.10) device ioctls on files
  it opens are denied;
- not signal processes outside the sandbox, nor connect to abstract Unix sockets
  (Landlock ABI 6, Linux 6.12; the notice says when the kernel is older).

Plan mode runs commands read-only, and from Landlock ABI 4 with TCP blocked; on
ABI 3 the notice says commands keep network access. MCP stdio servers run under
the session ceiling (the writable set, network on) whatever the mode, each in its
own session and process group, which shutdown stops while the server is alive.
rustain's own `git` runs on trees a command could write (subagent scratch copies,
merge-back into the workspace) are confined the same way and never run hooks or
fsmonitor commands.

```toml
[sandbox]
adapter = "auto"          # "auto" (default), "landlock" (required) or "noop" (off)
writable_roots = ["~/.local/share/my-tool"]   # widen the writable set
network = true            # false: block TCP bind/connect (ABI 4+)
deny_read = ["~/.aws"]    # paths commands cannot read
```

`--sandbox-adapter auto|landlock|noop` overrides `adapter` for one run.

**Where `[sandbox]` may be set.** The built-in default, your user config
(`~/.config/rustain/config.toml`), `RUSTAIN_SANDBOX__*` variables, the command line
and `-c` decide it. A checkout's own files (`.rustain/config.toml`,
`.claude/rustain-settings.json`) and the active profile can only tighten it — a
stronger `adapter`, `network = false`, extra `deny_read`. Anything weaker they set
(`adapter = "noop"`, `network = true`, `writable_roots`) is ignored, and the notice
names the file and key at warning level: a sandboxed command can write the
workspace, so it must not be able to switch the next session's sandbox off.

**Notices.** The sandbox status reaches you before the first tool call: a notice
in the TUI, one stderr line for `rustain ask`, a stderr line for `rustain acp`, a
daemon log line, and a `Sandbox` row in `rustain doctor`. It lists the extra
writable roots, which layer chose the adapter, and any ignored setting. The YOLO
status reads "YOLO confined to the workspace" or "YOLO NO SANDBOX".

| Situation | Normal, AutoEdit, Plan | YOLO |
|---|---|---|
| Linux, Landlock ABI 3+ | confined | confined |
| A writable root is `/`, your home directory or a parent of it (for example, rustain started in `~`) | confined, with a warning that writes are not bounded | refused |
| Linux, `auto`, no usable Landlock | runs unconfined, with a warning | refused: `/mode yolo` keeps the current mode, `ask --yolo` exits non-zero |
| `adapter = "landlock"`, no usable Landlock | startup error (`rustain doctor` starts no MCP server) | startup error |
| `adapter = "noop"` | unconfined, with a notice | allowed, "NO SANDBOX" |
| macOS, Windows | unconfined, with a notice | allowed, with the notice |

A command that cannot be confined fails; it is never run unconfined.

**Escape hatches.** `adapter = "noop"` (or `--sandbox-adapter noop`) turns the
sandbox off for the whole session; `writable_roots` widens the writable set. There
is no per-command escalation. Commands that write outside the writable set (`cargo
install`, `npm -g`, `pip install --user`) fail until you add a root or switch the
sandbox off.

**Residual risks.** Reads outside the deny set (`~/.ssh`, `~/.aws`, …) are allowed
and, with the network on, can leave the machine. Services reachable over Unix
socket files — the session D-Bus (`systemd-run --user`), `tmux`, X11, `docker.sock`,
the rustain daemon socket — act outside the sandbox on a command's behalf. Inside
the workspace everything is in reach, including `.git` (hooks run later, when you
run git yourself) and build scripts: the workspace is the blast radius. Network
control covers TCP only (not UDP). A denied path inside a writable root, or a
writable root inside a denied directory, stays readable; the notice lists it, and
warns when rustain's credential store is one of them.

## Profile system

Profiles are named TOML files that compose one adapter per port dimension:

```toml
# profiles/personal-assistant.toml
extends = "base"

[persona]
adapter = "custom"
system_prompt_file = "prompts/assistant.md"

[memory]
adapter = "daily-log"

[session]
adapter = "daemon"

[channel]
adapter = "telegram"

[scheduler]
adapter = "cron"
```

Three built-in profiles ship with the binary:

| Profile | Persona | Memory | Session | Channel | Scheduler |
|---|---|---|---|---|---|
| **base** | minimal | project-scoped | local | TUI only | none |
| **coding** | coding agent | project-scoped + long-term | local | TUI only | none |
| **personal-assistant** (preview) | assistant | daily-log | local | terminal | none |

Switch at runtime via the TUI or CLI. Custom profiles are TOML files in
`~/.rustain/profiles/` or `.rustain/profiles/`.

**Subagent delegation** (`task` tool, `@Agents/<name>`, plan delegation) requires
the `composite` tools adapter, which only **`coding`** selects by default. `base`
and custom profiles that extend it compose a plain builtin tools adapter and will
**not** expose the `task` tool — `rustain doctor` reports this on the `Profiles`
line. To enable delegation in any profile, set `[tools] adapter = "composite"`.

## Four-layer extensibility

```
Layer -1: Ports          What the agent IS (27 port traits, composed by profiles)
Layer  0: Built-in tools What the agent ships with (bash, read, write, edit, glob, grep, web fetch)
Layer  1: Agent Skills   Markdown-based procedural knowledge (agentskills.io standard, 30+ tools)
Layer  2: MCP            Tool-level interop via external servers (stdio/Streamable HTTP)
Layer  3: A2A            Agent-to-agent delegation (localhost/LAN/internet)
```

- **WebFetch** retrieves public HTTP(S) pages as UTF-8 text, up to 64 KiB.
  It does not execute page content or use provider credentials or proxies.
  It follows the existing elevated-tool approval rules and is blocked when
  the effective [sandbox](#sandbox) policy disables network access.
- **Agent Skills** follow the open standard at agentskills.io — any skill from
  Claude Code, Codex, Gemini CLI, or Cursor works in Rustain without
  modification. Discovery paths: `.agents/skills/`, `.rustain/skills/`,
  `.claude/skills/`, `~/.agents/skills/`.
- **MCP** extends the tool set via server processes (confined by the
  [sandbox](#sandbox) on Linux) and remote
  servers. Supports **stdio** and **Streamable HTTP**; legacy SSE is rejected
  per ADR-06-08 (the MCP spec deprecated it on 2025-03-26) — use a proxy such as
  `mcp-proxy`, or a server that speaks Streamable HTTP.
- **A2A** enables agent-to-agent delegation. Rustain acts as both client (discover
  and delegate to remote agents) and server (accept tasks from external agents).

All layers are governed by one unified permission system with three modes:
Normal (prompt for each tool), YOLO (auto-approve tools; on Linux every command
stays confined to the workspace by the [sandbox](#sandbox)), and Plan
(propose-then-execute).

## Project status & roadmap

**Status: v1.0.2.** The previous published release is v1.0.1. Epics 1–18 and 21 are closed in
the sprint ledger; Epics 19 (team journeys) and 20 (OAuth sign-in for the
supported providers) are still open there for their remaining rows. The release
assets carry the `self-update`, `relay-server`, `a2a`, `p2p`, `telegram`,
`cron` and `slack` features.

| Phase | Milestone | Status |
|---|---|---|
| **v0.1** | Streaming chat, tool execution, permission system, session persistence | Shipped (Epics 1–4) |
| **v0.5 (early phase)** | Agent Skills, MCP, sub-agents, plan mode, multi-provider | Shipped (Epics 5–10) |
| **v0.75 (early phase)** | Memory tiers, context assembly, windowing, vector search | Shipped (Epic 11) |
| **v1.5 (early phase)** | A2A client, P2P peer transport, multi-agent orchestration | Shipped (Epics 17–18); release assets carry `a2a,p2p` from `v0.2.0` |
| **v0.4.0** | OAuth sign-in (Epic 20), federation features in release assets, TUI layered modals (Epic 21) | Shipped |
| **v0.4.1** | Patch: `--version` prints the real features and protocol versions; the OpenAI-compatible stream decoder accepts GitHub Copilot Chat chunks without an `object` field and reports empty, error and non-stream replies; clearer Copilot login and model-refusal messages; macOS install guide; TUI test-suite refinement | Shipped |
| **v0.5.0** | Completion lane: Telegram and cron in the release assets; persona loaded from the profile's `config.file`; config-resolved MCP servers in the daemon; Tier-1 skill catalog in the TUI and ACP system prompts; turn, duration and cost limits for `rustain ask`; usage counted once and recorded for `ask` and ACP; signed `install.sh` installer; per-session write authority and owned rewind; provider credentials kept out of MCP server and bash tool environments; whole-plan cancel; Agents-tab delegation rows open the peer thread for follow-ups | Shipped |
| **v0.6.0** | Slack channel (C-12) in the release assets: Socket Mode direct messages from allowlisted users, a `rustain init` channel step and attached adapter link health; startup sweep of orphaned session temp files (d-24b); the daemon child and service unit use the CLI-resolved `--profile` | Shipped |
| **v0.7.0** | Signed release assets for Linux and macOS | Shipped |
| **v0.8.0** | Confined default-off hooks, reasoning-effort controls across providers and surfaces, mid-turn steering, per-child spend allowances, loopback-only OAuth for MCP HTTP servers | Shipped |
| **v1.0.0** | Hardening: containment and cost control; hooks on the TUI, ACP and daemon surfaces, syntax-highlighted code blocks, provider stream-completion fidelity (an incomplete reply is never reported as complete) | Shipped |
| **v1.0.1** | Patch: on narrow terminals (80 columns) the status bar drops the reasoning-effort chip before it would hide the `^X menu` hint or the log badge; hosted CI runs only the release-anchoring lanes (default-off feature lanes run on manual dispatch) | Shipped |
| **v1.0.2** | Patch: an attached terminal no longer loses frame sync when a key or tick arrives mid-frame (no more `frame too large` disconnects); the status bar measures mixed-script model names the way they are painted, so the effort chip never pushes `Ready` off the row | Current release |
| **v2.0** | Dynamic adapter loading, community hub | Planned |

Detailed sprint tracking in
[`sprint-status.yaml`](../_bmad-output/implementation-artifacts/sprint-status.yaml).

## Contributing

Rustain is built under the **BMad Method** — planning artifacts (PRD,
architecture, epics, stories) drive implementation, and conformance tests
enforce architectural invariants on every change.

### Getting started

1. Clone and build:
   ```sh
   git clone https://github.com/lunarpulse/rustain.git
   cd rustain
   cargo build
   ```

2. Run the test suite:
   ```sh
   cargo test
   cargo clippy --all-targets
   cargo fmt --check
   ```

3. Read the architectural docs in [`docs/`](docs/) and the conformance test
   README in [`tests/CONFORMANCE_README.md`](tests/CONFORMANCE_README.md).

### Guidelines

- **Hexagonal discipline:** domain imports nothing external. Adapters import
  only from domain. `main.rs` is the sole composition root.
- **Conformance tests:** 47 tests enforce architectural invariants (dependency
  rules, async lock policy, namespace conventions). They must pass before merge.
- **Async lock policy:** prefer `tokio::sync::RwLock` / `Mutex` in adapters and
  infrastructure, and release write guards before `.await` points. Clippy's
  `await_holding_lock` rejects a `std::sync` guard held across `.await`.
- **Port-first design:** new capabilities start as a port trait in `domain/ports/`,
  with a noop stub and a conformance test, before any adapter is written.

## License

Licensed under the [MIT License](LICENSE).

The bundled syntax-highlighting grammars are third-party data; their provenance and licence terms
are in [`src/adapters/tui/markdown/syntax_assets/NOTICE.md`](src/adapters/tui/markdown/syntax_assets/NOTICE.md).
