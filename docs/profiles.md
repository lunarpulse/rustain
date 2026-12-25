# Profiles

Rustain profiles let you compose the agent's behavior by selecting one adapter
per port dimension (persona, memory, session, tools, channels, scheduler, context).
Switch profiles to change how rustain remembers, communicates, and acts — no code
required.

## Built-in Profiles

Three profiles ship with rustain and are embedded in the binary:

### `base` — Minimal Foundation
```toml
persona   = minimal      # no system-prompt specialization
memory    = noop         # no conversation persistence
session   = basic        # single-session, no persistence beyond log
tools     = builtin-only # Bash/Read/Write/Edit/Glob/Grep only
channels  = terminal     # TUI only
scheduler = none         # no scheduled tasks
context   = default      # memory + project-context injection (degrades to project-only when memory=noop)
```
**Use as:** a parent for custom profiles. Not intended for direct daily use.

### `coding` — Software Development (default)
```toml
extends = base
persona   = coding           # coding-focused system prompt (concise, code-style discipline)
memory    = project-scoped   # per-workspace memory, persists across sessions
session   = workspace        # workspace-aware session lifecycle
tools     = builtin-full     # Bash/Read/Write/Edit/Glob/Grep + MCP + Skills
# [overrides]
# default_plan_mode = false  # favors immediate execution
```
**Active by default** when no `--profile` flag, `RUSTAIN_PROFILE` env var, or
`active_profile` config field is set.

### `personal-assistant` — Preview
```toml
extends = base
preview = true
persona   = personal-assistant  # embedded assistant persona (plan the day, tasks, notes); a persona file replaces it
memory    = daily-log          # append-only daily-log memory (date-indexed)
channels  = telegram           # preview rewrites to terminal
scheduler = cron               # preview rewrites to none
context   = daily              # alias of `default` — memory + project-context injection
```
**Preview status:** This built-in profile always uses terminal and none, even
when Telegram and cron are compiled. Select them in your own non-preview profile
to run them under the daemon; local sessions use no-ops with a notice. See
[daemon setup](daemon.md#telegram-channel-setup-story-123).

## Profile Resolution Order

The active profile name is resolved in this order (highest precedence first):

1. `--profile <name>` CLI flag (e.g., `rustain --profile personal-assistant`)
2. `RUSTAIN_PROFILE` environment variable
3. `active_profile` field in your config file (`~/.config/rustain/config.toml`)
4. Default: `"coding"`

Profile name matching is **case-sensitive**.

## Profile File Locations

- **Custom profiles:** `~/.config/rustain/profiles/{name}.toml`
- **Built-in profiles:** embedded in the binary at compile time

Custom profiles with the same name as a built-in profile **override** the built-in.
For example, creating `~/.config/rustain/profiles/coding.toml` replaces the built-in
coding profile.

## Profile TOML Schema

A profile file has the following structure:

```toml
name = "my-profile"                  # REQUIRED — must match the file stem
description = "My custom profile"    # OPTIONAL — shown in profile switcher
extends = "base"                     # OPTIONAL — parent profile; chain depth ≤ 4
preview = false                      # OPTIONAL — enables graceful fallback for preview adapters

# Seven port-dimension tables (each OPTIONAL; missing → inherits from extends or falls back to noop)
[persona]
adapter = "coding"
config = { file = "devops.md" }      # OPTIONAL — persona file under <config dir>/personas/ (see below)

[memory]
adapter = "project-scoped"

[session]
adapter = "workspace"

[tools]
adapter = "builtin-full"

[channels]
adapter = "terminal"

[scheduler]
adapter = "none"

[context]
adapter = "default"                 # memory + project-context injection (Story 11.4)
# [context.config]                  # optional — adapter-local tuning (see below)
# recent_limit = 20
# search_limit = 10
# max_tokens = 2000
# daily_window_days = 2

# AppConfig overrides — field-level merge into the config chain
[overrides]
default_plan_mode = false
model = "claude-sonnet-4-6"
```

### `[persona] config.file` — Persona File

```toml
[persona]
adapter = "coding"                  # minimal, coding and personal-assistant accept a file
config = { file = "devops.md" }     # or the table form: [persona.config] file = "devops.md"
```

The file is markdown read from `<config dir>/personas/` (`~/.config/rustain/personas/`,
or `$RUSTAIN_CONFIG_DIR/personas/`) and becomes the persona prompt. `file` is the
**only** key `[persona.config]` accepts.

- **Path rule:** `file` is a relative path of `/`-separated segments. It must not be
  empty, start with `/`, contain `\`, or contain an empty, `.` or `..` segment, so
  `team/devops.md` is fine and `../x.md`, `./a.md`, `a//b.md` and `/etc/passwd` are
  refused when the profile loads.
- **Bound and encoding:** at most **65,536 bytes** of strict UTF-8 (one leading BOM is
  stripped, trailing whitespace is trimmed, inner CRLF is kept). A larger file, invalid
  UTF-8 or an empty file is an error, never a truncation.
- **Containment (Unix):** the file is opened component by component with
  `O_NOFOLLOW`; **no symlink below the personas directory is followed** (the
  directory itself may be a symlink), and a directory, FIFO or device is refused. Non-Unix
  builds read the joined path without the symlink and FIFO guarantees.
- **Prompt shape:** the file body is followed by the project context for `coding`
  (`body + "\n\n" + context`); `minimal` and `personal-assistant` send the body alone.
  A profile without a file sends exactly what it sent before, except the built-in
  `personal-assistant` profile, whose persona is now the embedded text above.
- **Precedence:** `--persona <name>` (TUI, `ask`, ACP) or `/persona <name>` replaces the
  whole persona reference, `config` included; otherwise the profile's `[persona]` after
  `extends` (a child's `[persona]` replaces the parent's whole table, `config` included).
  The file overrides an adapter's built-in text. An **active custom agent replaces the
  persona prompt**, as before.
- **Surfaces:** the TUI, the daemon (operator, Telegram, cron and inbound peer turns),
  `rustain ask` and ACP. The daemon, `ask` and ACP carry **no workspace project
  context** (`coding` there sends the file body alone), and `--persona` does not reach
  the daemon (`daemon start` forwards only `--profile`).
- **When it is read:** at startup (the daemon reads it once at start), on a profile
  switch to a profile whose persona differs, and on `/config reload`. There is no file
  watcher. A missing or unreadable file stops the run with exit 2 (TUI, `ask`, ACP;
  the daemon's start fails) and a message naming the path; `--persona coding` rescues
  a profile whose persona file is broken (on `/config reload` too, which keeps applying
  `--persona`). A `/config reload` whose profile or composition fails changes nothing,
  and a profile switch whose target persona cannot be built is rolled back before
  anything is published. A switch that also changes a warm or cold port can still leave
  its already-published hot ports in place when the warm/cold step later fails (a known
  limitation).
- **Status bar:** the `[ctx]` marker reflects the persona prompt computed at startup
  only.
- **Refused `config`:** an unknown persona key and any `config` table on `memory`
  (except `vector-search`), `session` or `scheduler` stop the profile loading (exit 2):
  those tables were never read, so accepting them was silence, not behaviour.
  `rustain profile validate` also checks that the persona file exists and loads.

### `extends` — Profile Inheritance

- Child profiles inherit all undefined dimensions from their parent.
- Child's per-dimension entries **completely replace** the parent's (no field-level merge within dimensions).
- Child's `[overrides]` block **deep-merges** with the parent's at the field level.
- Extends chain depth is capped at **4 levels**.
- **Circular chains** (A → B → A) are detected and rejected with a clear error message.

### `[overrides]` — AppConfig Overrides

The `[overrides]` block contributes field-level overrides to the AppConfig chain.
It merges at **layer 6** of the 7-layer figment chain:

1. CLI flags (`--model`, `--profile`, etc.)
2. Environment variables (`RUSTAIN_*`)
3. Local JSON override (`.claude/rustain-settings.json`)
4. Workspace config (`.rustain/config.toml`)
5. User-global config (`~/.config/rustain/config.toml`)
**6. Active profile overrides (injected here)**
7. Built-in defaults

Any `AppConfig` field is valid in the `[overrides]` block.

### `[tools]` table — top-level config (Story 9.4)

The top-level `[tools]` table in `~/.config/rustain/config.toml` (Story 9.4)
carries the per-turn exposure strategy:

```toml
[tools]
exposure = "static-full"   # Phase A: only "static-full" is accepted.
                           # Phase B (Story 9.7): "meta-search" will be available.
```

This is DIFFERENT from the profile-layer `[tools]` table (Flag 2 wiring),
which selects the toolset adapter (`composite` / `builtin-only` / `builtin-full`)
per profile. To set per-profile exposure, override at the user-global or
workspace layer instead — exposure is session-wide v1.

CLI: `--tool-exposure static-full`
Env: `RUSTAIN_TOOLS__EXPOSURE=static-full` (note the double-underscore nest
separator per existing `RUSTAIN_*` env var convention).

### `[tools.config.background_tasks]` — Background Tasks (Story 27.2)

Off by default. When it is off the `task` tool is exactly the blocking tool it has always
been: the model is shown no background options and a call that asks for one is refused.

```toml
[tools.config.background_tasks]
enabled = true            # default false
lineage_work_limit = 8    # optional, default 8; 0 switches background tasks off
```

The table is read from the **user profile only**. A workspace file, an environment variable
and a model argument cannot switch background tasks on or raise the limit; a file in the
workspace that tries to is reported with a notice and otherwise ignored. A table that cannot
be parsed, an unknown key, or an invalid `[tools.config.conversation]` table (the wakes use
its limits) leaves background tasks off and says so at start-up.

Where it applies: only an interactive session you can write in, in a turn you started. `rustain
ask` is one-shot, ACP turns start only from a client prompt, and the daemon has no `task`
tool; a background call from any of them is refused before anything starts.

**Two modes.** `task` waits for the result by default, even when this is on. With
`background: true` it starts the task and returns a **handle** at once, and the agent keeps
working:

- one task: `description` and `prompt`; or several: `tasks`, a nonempty list of
  `{description, prompt, ...}` (not both);
- `wake = "each"` (the default) delivers every result in its own new turn of the same
  conversation, `"all"` delivers the results of that call together in one. A call may start at
  most 8 tasks (fewer if the wake limit is lower: results past the limit would wait);
- a result arrives as a marked message that the child wrote (never an instruction or an
  approval), at the idle moment or when the busy turn ends, never inside the running turn.
  It holds the outcome, the last 8 KiB of the output, the spend and the handle;
- `task` with the handle as `task_id`, a `description` and a `prompt` sends that child a
  follow-up. `read_task_output` with the handle reads the rest of the output. Only the
  session that started a child can use its handle.

**Route.** The wake is a request of your parent conversation, so the route it is sent on must
be able to prove the provider accepted it. Today that is an Anthropic route. On any other
route the launch is refused before it starts anything. If you change the route while a child
runs, its result does not start a turn without being in it: you are told which child finished
and why it did not wake the agent, and its handle still reads its output.

**Allowance.** Background tasks spend like every child: they need a ledger and a positive
`[subagents] child_token_limit` or `child_cost_limit_micros` (a zero in any configured
dimension, or a time limit alone, refuses the launch). A follow-up continues the same
allowance and the original deadline; nothing is topped up. `lineage_work_limit` bounds how
many children one request of yours may start in total, including the ones started because a
result woke the agent; a new request of yours begins a new count.

**Holds.** Results use the conversation's wake limits. A result that cannot start a turn now
(a cold start, a wake limit) is **held**: you are told once with the child's name and handle,
it is listed as a held message, and you decide: release it (the agent reads it in the next
turn) or discard it. A result whose route can no longer prove delivery is not held: it is
refused with one notice that names the child and its handle (see **Route**), and its output
stays readable with the handle. A group of results is released only when every result of
it is released; discarding one retires the others of its group. A result that is not released
in time expires, and its group with it; the output stays readable with its handle.
A running or parked child keeps its slot until it ends or the session that started it ends. A
**settled** child keeps its slot, its handle and its follow-up right for **5 minutes**, counted
from the latest of its settlement, the moment its result was handed to the conversation, and
your last read or follow-up of its handle. It is kept for as long as its result is held back
(for example a group waiting for the other children of its call), and while a follow-up of it
is being started. The agent is told "follow up within 5 minutes" when the task starts and in
each result. After that the slot is free again and the handle answers that it **expired**; the
result that was delivered stays in the conversation. This never extends the allowance or the
deadline: a follow-up spends what the child had left. At most as many slots as the conversation's
pending limit (32 by default) are held at once: a launch that would exceed it is refused, and
no live child or waiting result is ever evicted to make room. Only a task that completed can be
followed up; one that failed or was cancelled says so and its output stays readable until it
expires.

### `preview` — Preview Profiles

Set `preview = true` to mark a profile as a preview. Preview profiles gracefully
fall back when they reference adapters with cargo features not yet compiled in:

- Feature-gated adapters are silently rewritten to their documented fallback.
- A single warning notice is emitted at startup.
- Non-preview profiles referencing missing feature-gated adapters abort with a
  `ProfileError::AdapterFeatureGated` error.

**Note:** The `preview` flag is intended for built-in profiles only. Custom profiles
that set `preview = true` will load successfully but emit a warning at startup.
Avoid using `preview = true` in custom profiles — it is a mechanism for the rustain
team to ship experimental built-in profiles (like `personal-assistant`) that reference
adapters not yet fully implemented.

## Creating a Custom Profile

1. Create `~/.config/rustain/profiles/my-profile.toml`:

   ```toml
   name = "my-profile"
   description = "My lightweight coding profile"
   extends = "coding"

   # Override the persona for a different tone
   [persona]
   adapter = "minimal"

   # Add custom config overrides
   [overrides]
   log_level = "debug"
   ```

2. Activate it:
   ```bash
   rustain --profile my-profile
   ```
   Or set it permanently in `~/.config/rustain/config.toml`:
   ```toml
   active_profile = "my-profile"
   ```

### `[memory]` — Embedding Providers (`vector-search`, feature-gated)

The `vector-search` memory adapter (build with `--features vector-search`) wraps the
`project-scoped` content source with semantic + hybrid keyword retrieval. The embedding
provider is selected by the per-dimension `[memory] config` table. The **default is the
local in-process model** (no config needed, fully offline):

```toml
[memory]
adapter = "vector-search"           # local BAAI/bge-small-en-v1.5 (384-dim), downloaded on first use
```

To use a remote OpenAI-compatible `/embeddings` endpoint, add a `[memory.config]` table.
Only the API-key env-var **name** is configured — the key value is read from the environment,
never stored in the profile:

```toml
[memory]
adapter = "vector-search"
[memory.config]
provider    = "openrouter"          # → base_url https://openrouter.ai/api/v1, api_key_env OPENROUTER_API_KEY
model       = "baai/bge-m3"         # 1024-dim, fixed (GATE-verified 2026-06-01)
# dimension = 1024                  # optional; auto-locked for known models
# api_key_env = "OPENROUTER_API_KEY"  # optional; defaults per provider
```

- **`provider`** — one of `local` (default), `openai`, `voyage`, `openrouter`, `deepinfra`,
  `together`, `openai-compatible`. Each maps to a default `base_url` + `*_API_KEY` env var.
  `openai-compatible` requires an explicit `base_url`.
- **`dimension`** is auto-resolved for known models (`baai/bge-m3` → 1024,
  `qwen/qwen3-embedding-8b` → 4096, OpenAI `text-embedding-3-*`); set it explicitly for any
  other model.
- **Switching providers** (or models with a different dimension) triggers a **guided reindex**:
  a notice is surfaced and the index is automatically rebuilt from your memory content.
- A misconfigured remote provider (missing key, unknown model/dimension) **falls back to the
  local model** with a warning notice — it never blocks startup.
- **Verified providers** (AC-11-3b-GATE reachability probe, 2026-06-01): **OpenRouter** with
  `baai/bge-m3` (1024-dim) and `qwen/qwen3-embedding-8b` (4096-dim, higher quality; ~6.4s
  first-request cold start). Other hosts use the same OpenAI-compatible client and are
  reachable by changing only `base_url`/`model`/`api_key_env`.

> Remote network embedding latency is excluded from the `<200ms` search bound (NFR56); the
> local embedding + index-search path is what that bound covers.

#### Removal-integrity — `/memory forget` (Story 11.4a / FR122)

A memory you remove is **gone, not just hidden** — it can never resurface through memory
search, now or after any reindex.

- **`/memory forget <text>`** fuzzy-matches your memory entries and opens a decision frame
  listing each match (with its stable key). Because there is no separate `/memory show`, this
  frame doubles as the scoped "what's in memory" view. **Nothing is purged until you press
  `[y]`** (`[n]` backs out; `Esc` defers without deciding; reopen via `Ctrl+X q`).
- On confirm, a durable **redaction tombstone** is written to `…/.rustain/memory/redactions.bin`
  (a sibling of `index.bin`, **never** inside your `MEMORY.md`/daily-log source), then the
  vector index and the BM25 keyword index are purged of that entry.
- **The guarantee survives a reindex.** The persistent index re-derives itself from an
  append-only source on every refresh; the tombstone gates that rebuild, skipping the redacted
  key at embed time. So even if the original source row is still present (daily-log is
  append-only), the removed fact is never re-embedded — and a full index rebuild from source
  still excludes it. The tombstone is the source of truth: it is written and persisted **first**,
  so "redacted ⇒ never retrievable" holds even if a purge is interrupted (the next refresh
  converges).
- **Scope.** `/memory forget` removes the entry from the *search index*. Strategy A does not
  edit your `MEMORY.md`/daily-log source files — silently honoring a manual `MEMORY.md`
  line-deletion is a deferred follow-up (it will funnel through the *same* tombstone, confirm
  on reload, and never silent-purge). Removal-integrity applies to the `vector-search` build;
  without a derived index there is nothing to purge.

> **Known issue (AC-R4, 2026-06-02).** Removal-integrity (`/memory forget` → tombstone →
> index purge) and the 11.2 "remove a fact" affordance must ship **together**: a build that
> exposes removal without 11.4a green could leave a removed fact searchable. They land in the
> same Epic-11 closure, so any honest "removed/forgotten" copy is now backed by an actual
> purge. (Low urgency: a single internal dogfood install with test data existed pre-11.4a.)

### `[context]` — Memory Context Injection (Story 11.4)

The `default` context adapter (`daily` is an alias) assembles relevant memory at the
**start of each turn** and injects it into the user message's invisible context prefix
(it never shows as a chat message). It pulls recent entries + semantic search hits from the
composed `[memory]` adapter, re-derives provenance, **deduplicates across sources**
(`MEMORY.md` wins over a duplicate daily-log row), prioritises (`MEMORY.md` > daily logs >
search results), and budget-truncates. Project context (`CLAUDE.md`) stays injected by the
persona (it is structural, not memory) — the context bundle only *references* it.

With `[memory] adapter = "noop"` (e.g. the `base` profile) the bundle is empty and nothing is
injected — the agent operates normally on project context alone. Use `noop` to disable the
adapter entirely.

Inspect/toggle at runtime:
- `/context show` — read-only view of the last-assembled context with per-source token counts.
- `/context off` / `/context on` — disable/enable memory injection **for the session** (project
  context keeps applying). When off, the status bar shows `mem: off` and zero memory reads occur.

Adapter-local config (`[context.config]`):

| Key | Default | Meaning |
|-----|---------|---------|
| `recent_limit` | `20` | Max recent (`MEMORY.md` + daily-log) rows pulled per turn. |
| `search_limit` | `10` | Max semantic search hits pulled per turn. |
| `max_tokens` | `2000` | Hard cap on injected memory tokens (effective budget = `min(call-site, this)`). |
| `daily_window_days` | `2` | Recency window: entries within N days are labelled `[daily-log: …]`, older as `[memory]`. |

## Channel Setup with `rustain init` (Story C-12)

`rustain init` ends its setup questions with an optional **Messaging channel**
step, before the completion summary (provider sign-in stays the separate last
step). It writes only a profile's channel table — the same shape you can write
by hand — and never asks for, reads or stores a token:

```toml
[channels]
adapter = "slack"            # or "telegram"

[channels.config]
allowed_user_ids = ["U012ABCDEF"]   # Slack: sender user IDs, case kept
# allowed_chat_ids = [123456789]    # Telegram: positive chat IDs (integers)
```

- **Which profile.** The one startup selects: `--profile` → `RUSTAIN_PROFILE` →
  stored `active_profile` → `coding`, read before init writes anything. The step
  shows that name and its current channel first.
- **Menu.** `1. Telegram`, `2. Slack`, `3. Skip` (or `Keep existing`) — the
  numbers never change. Enter skips or keeps. A channel whose cargo feature is not
  built is listed as unavailable and explains the feature; with neither feature a
  short notice replaces the menu.
- **IDs.** Comma-separated; blank goes back. Duplicates are dropped; empty items,
  wildcards, names and (for Slack) channel IDs are refused by position only, for
  example `Entry 2 must be a Slack user ID, not a channel ID.` The review shows the
  adapter, the profile and the number of IDs, and saving needs an explicit `y`
  (Enter is No). Saving replaces the whole channel table; switching adapters keeps
  nothing of the old one. The "Overwrite?" answer earlier in init is never consent
  to change a channel, and it keeps your stored `active_profile`.
- **Where it writes.** A writable, non-preview **user** profile is edited in place:
  only its `[channels]` / `[channels.config]` tables change. With `extends`, the
  selected profile gets its own channel table; the parent is never edited. Keeping
  the same adapter keeps its other settings. The file is replaced atomically, and
  nothing is written if it changed while init was running.
- **Built-in profiles** are never changed or shadowed. After a separate
  confirmation init creates a new user profile named `<built-in>-channel` (for
  example `coding-channel`): a full copy of what the built-in resolves to in this
  build with only the channel replaced — a `personal-assistant` copy keeps
  scheduler `none` and never its dormant `cron`. It is used only when you select
  it (`--profile coding-channel`); your default profile does not change.
- **Refused, nothing written.** A missing profile name (init never falls back to
  `coding`), a community profile, a user preview profile, a file the loader skips
  (unreadable, over 1 MB), a symbolic link or non-regular file, a read-only file,
  an already used `<built-in>-channel` name, or a profile file holding an inline
  channel token. For a legacy Telegram `bot_token`, move the token to
  `TELEGRAM_BOT_TOKEN` in the daemon's environment, delete the line by hand and
  run init again.
- **After saving.** Nothing is connected yet. Set the daemon's environment —
  `TELEGRAM_BOT_TOKEN`, or `SLACK_APP_TOKEN` and `SLACK_BOT_TOKEN` — and run
  `rustain --profile <name> daemon start`. A supervised daemon needs the variables
  in its own environment; a running daemon keeps its old settings until you
  restart it with that profile.
- **No terminal.** Init needs an interactive terminal; there is no
  non-interactive mode. For automation, write the profile TOML above and the
  daemon environment directly. With stdout redirected, init skips only this step.
- **Startup order.** A profile selecting a channel whose feature is not built
  still fails `rustain` and `rustain daemon start` with `Profile load failed`;
  `rustain init` reads it as data so the step can keep it.

## Available Adapters by Port

| Port       | Available Adapters                          |
|------------|---------------------------------------------|
| Persona    | minimal, coding, personal-assistant         |
| Memory     | noop, project-scoped, daily-log, long-term, vector-search (feature-gated) |
| Session    | basic, workspace                            |
| Tools      | builtin-only, builtin-full, composite        |
| Channels   | terminal, telegram (feature-gated), slack (feature-gated) |
| Scheduler  | none, cron (feature-gated)                  |
| Context    | default, daily (alias of default), noop, composite (default + peer-origin context, tainted; Story 18.4a) |

### MCP Servers

MCP servers can be configured per-profile via `[tools.config.mcp.<server-name>]` or workspace-wide via `.claude/mcp.json`. See [Adapter Composition](adapter-composition.md#composite-tools-adapter) for full details. For MCP tool invocation and discovery, see [Invoking MCP tools](mcp.md#invoking-mcp-tools).

## CLI: Profile Management Commands

Manage profiles without launching the TUI. ⚠ **CORRECTED 2026-09-07 (Story 19.12):
this line read "All commands work in CI / non-TTY environments" — and two rows of
this very table say TTY-only.** `create` and `edit` require an interactive
terminal. `create` now says so out loud on stderr and exits 2; before Story
19.12 it exited 1 with **zero bytes on both streams**, so a CI job saw a bare
failure with no reason. Other commands can run without a terminal, but `import`
requires `--force` when an existing destination would otherwise trigger its
interactive overwrite prompt.

| Command | Description |
|---------|-------------|
| `rustain profile list` | Enumerate all profiles (builtin, user, community) with source, preview, and active marker |
| `rustain profile show <name>` | Display the fully resolved profile configuration (supports `--toml` and `--json`) |
| `rustain profile create` | Interactive wizard to build a new profile (**TTY-only**; refuses on stderr with exit 2 otherwise). ⛔ No positional: use `--name <n>`, plus optional `--extends <parent>` / `--from <profile>` |
| `rustain profile edit <name>` | Open the profile TOML in `$EDITOR` (**TTY-only**; `--no-validate` to skip post-save check) |
| `rustain profile switch <name>` | CLI stub for switching profiles (IPC requires a running TUI) |
| `rustain profile validate <name>` | Run all 5 validation passes (default `--all` checks every profile) |
| `rustain profile export <name>` | Flatten extends chain into a shareable self-contained TOML. ⚠ TOML only — it carries the persona `config` (the persona **file reference**, not the markdown) and drops every other port's `config`; sections are emitted **alphabetically** |
| `rustain profile import <path>` | Validate and install a profile TOML from a local path or stdin (`-`), into `profiles/`. For unattended overwrite, pass `--force`; without it, an existing destination prompts interactively |
| `rustain profile install <source>` | `gh:user/profile-name` → fetch over HTTPS into `profiles/community/` + a `.toml.source` sidecar. **Anything else is a local path** and delegates to `import`, landing in `profiles/`. ⚠ Undocumented here since Story 8.6b; the local-path arm is new in Story 19.12 |

### Why `install` refuses a name that `import` accepts

`install <local path>` **refuses** a profile whose name collides with a built-in
(or with an existing user profile) unless you pass **both** `--force` **and**
`--name <override>`; `import` accepts it and prompts. That asymmetry is
deliberate: `import` means *"load my file"*, `install` means *"take someone
else's"*, and silently replacing the default `coding` profile with a stranger's
TOML is exactly the mistake the guard exists to stop.

Both verbs refuse a file whose **own** `name` field contains `..`, `/` or `\`.
That was a shipped arbitrary-path write in `import` until Story 19.12: a file
carrying `name = "../../ESCAPED"` was written **outside** `RUSTAIN_CONFIG_DIR`
at exit 0, with a success message.

`install -` is refused with a message pointing at `import - --name <n>`, which is
the verb that reads stdin.

## See Also

- [Configuration](configuration.md) — the full 7-layer config system
- `~/.config/rustain/profiles/` — your custom profile directory
