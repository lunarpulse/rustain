# Configuration

rustain merges configuration from 8 possible layers using [figment](https://crates.io/crates/figment). Each layer fills in values not set by higher-priority layers — field-level merge, not whole-file replacement.

## Layer priority (highest to lowest)

| # | Layer | Source | Format |
|---|-------|--------|--------|
| 0 | `-c` / `--set` overrides | `-c key=value`, `--set router.threshold_tokens=100000` | Parsed scalar key/value |
| 1 | CLI flags | `--model`, `--log-level`, `--snapshot-retention`, `--config-file` | Parsed args |
| 2 | Environment | `RUSTAIN_*` prefixed env vars | Env |
| 3 | Local override | `<workspace>/.claude/rustain-settings.json` | JSON (camelCase) |
| 4 | Workspace config | `<workspace>/.rustain/config.toml` | TOML (snake_case) |
| 5 | User-global config | `~/.config/rustain/config.toml` | TOML (snake_case) |
| 6 | Profile defaults | `~/.config/rustain/profiles/<name>.toml` (Story 8.2+) | TOML |
| 7 | Built-in defaults | `AppConfig::default()` | In-memory |

The *highest* layer that defines a key wins. Lower layers fill in fields not touched by higher layers.

`RUSTAIN_CONFIG_DIR` replaces the user-global configuration directory for both
application startup and `rustain config show`. Its `config.toml` is used from
every working directory; a workspace configuration remains an explicit higher
priority override.

### Providers are operator-owned

A `[provider.*]` entry sends your prompts and your credential to its `base_url`, so
providers come only from the bundled table and from operator-owned sources: your user
config file, an explicit `--config-file`, `-c`, the environment, and the profile you
selected (`--profile`, `RUSTAIN_PROFILE`, or `active_profile` in an operator-owned
layer, else the default). **Define providers in your user config or env.** The
`[provider]` and `[failover]` tables and `active_profile` of any other layer (the
workspace file or a local override) are ignored, whatever they say, with a warning that
never prints values: a workspace cannot add, change, disable or mention a provider
(local endpoints included), alter failover, or choose your profile.

**Config files and profiles must live outside the workspace.** A config file or profile
that the agent can write (inside the workspace or a temp directory, behind a symlink
into one, replaced after it was read, or a profile whose location cannot be verified,
which is every file profile off Linux) is refused: startup exits 2 with "A config file
or profile is inside the workspace or a temp directory ... use a path outside it".
None of its settings are applied. A writable-root request from a workspace or local layer that
would cover your config or profile directory is ignored with a warning (the sandbox
never honours writable roots from those layers), while a writable root you propose in
your own config that covers your config directory is refused. A config file you named with `--config-file` that cannot be opened (a typo, a moved
file, an unexpanded `~`) is the same error, exit 2, never an absent layer; only the
implicit, default-location files may be missing. A profile file that exists but cannot
be read (a dangling symlink, bad permissions) is an error too, never replaced by the
built-in profile of the same name; the profile you selected is resolved strictly
(only a genuinely missing file moves on to the next source; permission errors, an
oversized or non-UTF-8 file refuse the load). Every profile of the chain you selected (the profile and each
profile it `extends`) is resolved this way. `RUSTAIN_CONFIG_DIR` must name an existing
directory that holds a `config.toml` (an empty file is fine): a missing directory, or one
without `config.toml`, is an error (exit 2) and is never created, so a mistyped or emptied
path cannot start on the bundled providers. The default location is still created on
first run. `rustain init` reads profiles as data for its channel step, but it only offers
to sign in once the profile you selected (or the default) resolves strictly; otherwise it
stops with a fixed error (exit 2) before any credential prompt. Operator config and profile files must not be hard-linked: a file with more than one name is refused (exit 2), because another name inside the workspace could edit it in place. Symlinks to a single-link file are fine.

A bind mount that shows your config directory under a
writable root counts as exposure on Linux (decided from the mount table; if the table
cannot be read the file is treated as exposed); other platforms have no mount check
(residual WPB-10). A profile you named that
cannot be found is an error, never a silent fall back to the default profile.
`auth login` uses the same provider table the runtime resolves, and a `[failover]`
route must name an enabled provider in it or the load is rejected.

## Naming conventions

| Format | Canonical case | Examples |
|--------|---------------|----------|
| TOML (layers 4, 5, 6) | `snake_case` | `log_level`, `daily_limit_usd`, `cache_ttl_seconds` |
| JSON (layer 3) | `camelCase` | `logLevel`, `dailyLimitUsd`, `cacheTtlSeconds` |
| Env (layer 2) | `snake_case` with `__` nesting | `RUSTAIN_LOG_LEVEL=debug`, `RUSTAIN_BUDGET__DAILY_LIMIT_USD=5.00` |
| `-c` / `--set` (layer 0) | dot-path `snake_case` | `-c model=gpt-4o`, `-c router.threshold_tokens=100000` |

`RUSTAIN_LOCAL_SESSIONS=1` is not a configuration key and no layer can set it: only the
daemon's own launch environment turns on live local sessions and messaging between
them ([`daemon.md`](daemon.md#live-local-sessions-story-271)). It is read as the exact
value `1`; project config and peer traffic never enable it.

## Configuration reloading

Reload config without restarting rustain:

- **Unix:** `kill -HUP <pid>` (SIGHUP)
- **In-TUI:** type `/config reload` in the command input
- **Cross-process CLI:** `rustain config reload` (prints instructions — cross-process reload deferred)

On reload, malformed config is skipped and the previous config remains active. A `ConfigReloaded` event with `success: false` is emitted to telemetry subscribers.

## Examples

### Override model via CLI

```sh
rustain --model claude-opus-4-7
```

### Override one invocation with `-c` / `--set`

```sh
rustain ask \"summarize this\" -c model=gpt-4o -c router.threshold_tokens=100000
```

`-c` is ephemeral and is not written to any config file. Dot-path keys map to nested config sections, and values are scalar JSON leaves: numbers, booleans, `null`, or strings. Array/map replacement is intentionally out of scope; use a config file for those.

Credential-like keys are rejected because command-line arguments can leak through shell history or process listings. Use `rustain auth login <provider>` for API keys and tokens.

### Override log level via env

```sh
RUSTAIN_LOG_LEVEL=debug rustain
```

### JSON local override (Claude Code compatible)

```json
// <workspace>/.claude/rustain-settings.json
{
  "model": "claude-sonnet-4-6",
  "logLevel": "debug"
}
```

### User-global TOML

Provider availability is independent of the current directory: built-in keyed
providers unlock from home credentials or environment variables without a
`[provider.*]` entry. A configured entry replaces a built-in row wholesale when
its key matches, or when an enabled entry has the same `kind`. The runtime does
not write these catalogue defaults into files created by `rustain init`.

Entries must include `provider_id`, `model_id` and `api_key_env`. To hide a
built-in provider entirely, supply a complete entry with `enabled = false`;
an incomplete `[provider.openai] enabled = false` is not a valid configuration.


```toml
# ~/.config/rustain/config.toml
model = "claude-sonnet-4-6"

[budget]
daily_limit_usd = 10.00

[provider.openrouter]
provider_id = "openrouter"
kind = "openrouter"
model_id = "anthropic/claude-sonnet-4.6"
api_key_env = "OPENROUTER_API_KEY"
enabled = true
discover_models = true
```

The daily limit counts the recorded, priced turn calls of every rustain process
that shares the data directory: the TUI, `rustain ask`, ACP sessions, and the
daemon, including cron, channel and peer turns. Each call is recorded in
`<data dir>/usage/<session>.jsonl` (counts, model and ids, never message text).
A model with no price adds nothing to the sum. The TUI shows alerts; cron and
Telegram refuse new turns at or above the limit, and fail closed if the ledger
cannot be read. Peer turns, attached operator turns and `ask` are not stopped,
and a turn already running is not interrupted. Memory consolidation, compaction,
title generation, subagent calls and interrupted calls are not yet recorded.
A failed write is logged, not retried. Corrupt individual lines are logged and
skipped, so one torn line can omit one call's spend.

### Workspace TOML (override with `--config-file`)

```toml
# <workspace>/.rustain/config.toml
log_level = "trace"
# A `[provider.*]` table here is ignored: define providers in your user config or env.
```

```sh
rustain --config-file /path/to/custom.toml
```

### ChatGPT Codex subscription

Codex is separate from the `openai` API-key provider:

```toml
model = "gpt-5.6-luna"

[provider.openai-codex]
provider_id = "openai-codex"
kind = "openai-codex"
model_id = "gpt-5.6-luna"
api_key_env = "OPENAI_CODEX_OAUTH_TOKEN"
enabled = true
```

Authenticate with `rustain auth login openai-codex`, or supply a static OAuth
bearer through the named environment variable (not an OpenAI API key).
The top-level `model` selects the default model for turns; each provider's
`model_id` configures its entry and does not replace that global turn default.
The default base URL is `https://chatgpt.com/backend-api`. A `base_url` ending in
`/codex/responses` is used unchanged; one ending in `/codex` gains `/responses`;
any other base gains `/codex/responses` (trailing slashes are stripped first).
Stored OAuth credentials are eligible only on the official ChatGPT origin;
changing the origin never forwards a stored subscription token to a gateway.
An explicitly supplied environment bearer is operator-directed.

Configured aliases may use another map key with `kind = "openai-codex"` and
`provider_id = "openai-codex"`: the map key identifies the runtime entry while
`provider_id` selects the login credential rows. Codex seeds eight bundled
models and models.dev currently has no Codex source (OpenAI API-only models are
not promoted). With `discover_models = true` a signed Codex entry discovers its
live roster (`/codex/models`, then `/models`) and encrypted reasoning items are
replayed privately to the same provider, model and login generation. Refresh
preserves replay even when it first learns identity; same-account re-login
invalidates old-login items. Unscoped/old identity-scoped items load without
replay, preserving ordinary history; see `docs/auth.md`.
Upstream's 128,000-token maximum-output metadata has no rustain descriptor
consumer and is not a transmitted limit.

### xAI (API key and Grok subscription)

xAI has two built-in providers that need no configuration: `xai` (API key) and
`xai-oauth` (SuperGrok / X Premium+ device login). Both default to `grok-4.6`.
An explicit entry looks like:

```toml
model = "grok-4.6"

[provider.xai]
provider_id = "xai"
kind = "xai"
model_id = "grok-4.6"
api_key_env = "XAI_API_KEY"
enabled = true

[provider.xai-oauth]
provider_id = "xai-oauth"
kind = "xai-oauth"
model_id = "grok-4.6"
api_key_env = "XAI_OAUTH_TOKEN"
enabled = true
```

Authenticate with `rustain auth login xai` (key) or `rustain auth login xai-oauth`
(device code); `XAI_OAUTH_TOKEN` is a static OAuth bearer, not an API key.
Requests go to `<base>/responses`; discovery and key validation use
`<base>/models`. The default base is `https://api.x.ai/v1`; trailing slashes are
stripped, and a `base_url` equal to the default counts as unset. The base is
resolved per kind:

- `kind = "xai"`: a non-default `base_url`, else `XAI_BASE_URL`, else the default.
- `kind = "xai-oauth"`: a non-default `base_url`, else the default.
  `XAI_BASE_URL` is never read, so a shell override cannot redirect subscription
  tokens.

Stored `xai-oauth` credentials are eligible only when the effective base has the
official `https://api.x.ai` origin; another origin never receives a stored
subscription token (an explicitly set `XAI_OAUTH_TOKEN` is operator-directed and
is still sent). `xai` keys have no origin rule. For `xai-oauth`, `provider_id`
selects the login credential rows, so an alias map key with
`provider_id = "xai-oauth"` uses the same login.

### GitHub Copilot

`github-copilot` is a built-in provider that needs no configuration; it defaults
to `gpt-5.5` and bundles GitHub Copilot's 55 models. Which models an account may
use depends on its Copilot plan; see "Model availability depends on the Copilot
plan" in `docs/auth.md`. An
explicit entry looks like:

```toml
[provider.copilot]
provider_id = "github-copilot"
kind = "github-copilot"
model_id = "claude-sonnet-4.5"
api_key_env = "COPILOT_GITHUB_TOKEN"
enabled = true
```

Authenticate with `rustain auth login github-copilot` (device code, see
`docs/auth.md`) or set `COPILOT_GITHUB_TOKEN`. Each request picks its wire API
from the model id (Messages for `claude-haiku-*`, `claude-sonnet-*`,
`claude-opus-*`, `claude-fable-*` and `claude-mythos-*`; Responses for GPT-5/6,
Grok 4.x, `oswe` and MAI; Chat Completions otherwise, including older Claude ids
such as `claude-3-5-sonnet`). Leave `base_url` unset: requests then go to the
account's API endpoint learned at login (or its Enterprise root, or
`https://api.githubcopilot.com`). A `base_url` on `githubcopilot.com` or a
`*.githubcopilot.com` host still yields to the account endpoint; any other
`base_url` (a proxy) is used verbatim. The origin guard applies to the configured
`base_url`: a stored Copilot login is eligible only when it is unset or an
`https` host on `githubcopilot.com`; another `base_url` makes the stored login
ineligible, while an explicitly set `COPILOT_GITHUB_TOKEN` is still sent there.
The account endpoint reported by GitHub at login (and an Enterprise
`copilot-api.<domain>` root) is trusted as is, as in omp.
`COPILOT_INTEGRATION_ID` pins the `Copilot-Integration-Id` header.

### Google Cloud Code Assist (Gemini CLI subscription)

`google-gemini-cli` is a built-in provider that needs no configuration; its
bundled default is `gemini-3.1-pro-preview`. An explicit entry looks like:

```toml
model = "gemini-3.1-pro-preview"

[provider.google-gemini-cli]
provider_id = "google-gemini-cli"
kind = "google-gemini-cli"
model_id = "gemini-3.1-pro-preview"
api_key_env = "" # Required field; this provider has no environment credential.
enabled = true
```

Authenticate with `rustain auth login google-gemini-cli`; there is no API-key or
environment credential, so keep `api_key_env = ""`. Requests go to
`<base>/v1internal:streamGenerateContent?alt=sse`. The base is `base_url` with
trailing slashes stripped, else `https://cloudcode-pa.googleapis.com`. Stored
credentials are eligible only when that base has the official
`https://cloudcode-pa.googleapis.com` origin: a `base_url` on any other origin
leaves the provider locked and never receives the token. `provider_id` selects the
login rows, so an alias map key with `provider_id = "google-gemini-cli"` uses the
same login. This provider is unrelated to the `google` API-key provider.

### OpenRouter

`openrouter` is a built-in provider; its bundled default is `openai/gpt-5.5`. An
explicit entry looks like:

```toml
[provider.openrouter]
provider_id = "openrouter"
kind = "openrouter"
model_id = "openai/gpt-5.5"
api_key_env = "OPENROUTER_API_KEY"
enabled = true
```

Authenticate with `rustain auth login openrouter` (browser key minting or a
pasted `sk-or-` key, see `docs/auth.md`) or set `OPENROUTER_API_KEY`. Requests go
to OpenRouter's Responses API, `<base>/responses`; set
`RUSTAIN_OPENROUTER_RESPONSES=0` to use Chat Completions
(`<base>/chat/completions`) instead. The base is `base_url` with trailing slashes
stripped, else `https://openrouter.ai/api/v1`. Every inference request carries
`User-Agent: rustain/<version>`, `HTTP-Referer: https://github.com/lunarpulse/rustain`,
`X-OpenRouter-Title: rustain`, `X-OpenRouter-Categories: cli-agent` and enables
response caching (`X-OpenRouter-Cache: true`, `X-OpenRouter-Cache-TTL: 3600`).
No output cap is sent for the default token budget; `anthropic/*` models get an
ephemeral prompt-cache breakpoint. A model id with a routing suffix such as
`:nitro` is sent verbatim and keeps its base model's reasoning and image support.
Chat Completions resends a 408, 429, 5xx or transport failure at open up to five
times, as omp does.

### Notifications (`[notifications]`)

Transient notices (copy confirmations, model switches, warnings, errors) paint
as short toasts at the bottom of the chat pane and then expire; each one stays
reviewable in the Notification Log (`Ctrl+X n` or `/notifications`) for the
session. Lifetimes are whole seconds and are clamped to `[1, 60]`; a value
above that range (or `0`) is clamped and logged as a warning, whereas a
negative or non-integer value invalidates the config. The 60 s ceiling is not
configurable, so an error never outlives a minute on screen.

```toml
[notifications]
info_ttl_secs = 4      # default 4
success_ttl_secs = 4   # default 4
warning_ttl_secs = 10  # default 10
error_ttl_secs = 60    # default 60
```

Notifications are session-local and are never written to disk.

### First-launch tour (`[onboarding]`)

`/tour` starts a two-minute tour at any time in a local session: five steps (send a
message, inspect a tool call, answer a decision, open Mission Control or the command
palette, and open help), each shown on a card that names the real key and finishes only
when you really do the thing. `Enter` on a card starts the step and closes the card, `n`
skips a step, `Esc` or `Ctrl+C` leaves the tour; while a step waits for you every key keeps
its normal meaning and `/tour` brings the card back. Nothing is ever sent, approved or
denied by the tour. An attached session has no tour.

```toml
[onboarding]
offer_tour = true         # offer the tour on every local launch until it is finished or skipped; default false
persistent_hints = true   # keep the status-row key hints after the usual five sessions; default false
team = true               # the team defaults below; default false
```

Finishing or leaving the tour writes `tour_done = true` to `state.toml` in the config
directory (`~/.config/rustain/`, or `RUSTAIN_CONFIG_DIR`), next to the session counter that
fades the status hints; `config.toml` is never written. A launch that ends while the offer is
still open writes nothing, so the offer comes back. To see the offer again, delete the
`tour_done` line from `state.toml`; `/tour` replays the tour without touching it.

While a step waits for you, one muted row over the top of the conversation says what to
do (`Tour 3/5 · Answer a decision with Ctrl+X, Q · /tour`) and the place to look is shown
in reverse video: the composer's top border, the focused tool call's `[Enter] Inspect` cue (never
a code block's or reasoning's cue, never transcript text), the decision cue in the status row,
the mission strip (the status row's `^X menu` when the strip has given up its row on a short
terminal) or `^X menu`. Both only add emphasis: nothing moves. The guide row is painted before
any frame, so a frame that leaves its cells uncovered shows it dimmed; the reverse-video
highlight appears only on the bare screen (no frame open) and only while a step is armed.
A target that is not painted gets no highlight: at 60 columns the status row often has no room
for `^X menu`, and at 60x16 with a full composer (the only case where the strip gives up its row)
the mission-strip step has no highlighted target. The guide row covers the first row of the
conversation, so a tool line on that row is not highlighted until the conversation scrolls.

#### Team onboarding (`[onboarding] team = true`)

A team commits this to `<repo>/.rustain/config.toml` (or sets it in the user-global file, as
`RUSTAIN_ONBOARDING__TEAM=true`, or with `-c onboarding.team=true`):

```toml
[onboarding]
team = true
```

It adds a **defaults layer** below every explicit setting, nothing more: sessions start in Plan
mode (`default_plan_mode = true`), reasoning shows expanded (`[markdown] reasoning =
"expanded"`), the status hints stay (`persistent_hints = true`) and the tour is offered
(`offer_tour = true`). The list is closed and can only tighten or restyle, never loosen a
permission. Any value you set yourself in a workspace, user-global, environment, `-c` or
command-line layer wins at key level, so `default_plan_mode = false` in your own file keeps
Normal mode. A repository that turns the switch on can only make a session start in Plan
mode, expand reasoning, keep hints and show one offer card. A team file that still carries the
retired `[layout]` keys loads normally (see below).

### Retired layout keys (`[layout]`)

`[layout] density_mode` and `[layout.auto_panels] on_task_plan` are **retired and
have no effect**: the Focus/Monitor/Dashboard density model and the plan-start
auto-open of the Tasks sidebar no longer exist. An old config that still carries
them loads normally with every other key intact, `config show` no longer lists
them, and `-c layout.density_mode=…` is accepted without a warning and ignored.
There is no startup key for the read-only monitor either: it is an explicit
toggle, `Ctrl+X w`, on terminals at least 120 columns wide (the preference is
kept when the terminal narrows, and the column paints again when it widens).
The mission strip (the muted row above the status row) has no setting either: it
is always laid out and yields its row only when the Stage would drop below five rows.

### Code blocks (`[markdown]`)

On the local Stage a fenced code block of an assistant reply that is longer than
`code_max_rows` rows shows its first `code_max_rows` rows and a muted
`… N more lines` row inside the box (`… 1 more line` for one); the rest of the
block is one key away: focus it (the `▸` marker and `[Enter] Inspect` appear on
its first row) and press `Enter` to read all of it in the block viewer, where
`#` adds line numbers, `w` wraps, `v` shows the source and `c` copies the
exact source. The value is a whole number of rows, clamped to `[1, 1000]`: a
value outside that range (or `0` or a negative number) is clamped and logged as
a warning, whereas a non-integer value invalidates the config. It can be set per
profile, and `/config reload` applies a new value to every conversation
without a restart.

```toml
[markdown]
code_max_rows = 30   # default 30, range 1-1000
syntax_highlight = true   # default true
```

The cap applies to the local Stage only and to completed replies: code in the
reply that is still streaming, in reasoning, in system messages and in an
attached session always shows every row.

`syntax_highlight` colours a completed fenced code block whose info string names one of
these languages: `rust`/`rs`, `python`/`py`, `javascript`/`js`/`jsx`, `typescript`/`ts`/`tsx`
(coloured with the JavaScript grammar), `json`, `toml`, `yaml`/`yml`, `bash`/`sh`/`zsh`,
`markdown`/`md`, `html`, `css`, `c`, `cpp`/`c++`, `go` and `diff`. The language comes from the
fence alone, never from guessing at the code. A block that is still streaming (no closing fence
yet), an unknown or missing language, a block over 64 KiB or 2000 lines (or with a line over
2048 bytes) and a block whose highlighting takes longer than one second all stay plain. The
work runs on a background thread and is done once per distinct block, so a block closes plain
and takes its colours on the next repaint (within a quarter of a second). Highlighting only adds
colour and italic/bold to text that is already there: copying, the block viewer's source view,
line numbers and layout are identical with it on or off. With `NO_COLOR` (or a terminal without
colour) nothing is coloured. `false` turns it off, and `/config reload` applies the change to
every conversation. Builds made without the `syntax-highlight` Cargo feature never colour code.

### Thinking (`[markdown] reasoning`)

The model's thinking collapses to one muted row on the local Stage, in the
place where it happened: `◇ Thinking · 4.2s · 1.3k tokens`. The duration runs
from the first thinking chunk to the answer. The token count is the
provider's own figure only when the provider reports reasoning tokens before
the response ends (today the Responses API and Gemini CLI) and the response
had exactly one thinking run; otherwise (OpenAI chat completions, which
report usage after the end of the turn, and Anthropic, which reports none) it
is an estimate marked `~` (bytes ÷ 4). While the model is still thinking
the row reads `◇ Thinking… · 3.1s · ~120 tokens`.

Focus the row with `Tab` (the `▸` marker and `[Enter] Inspect` appear) and
press `Enter` to read the whole text in a window: `v` shows the source,
`/` searches, `c` copies the exact original text. `[markdown] reasoning =
"expanded"` keeps the text on the Stage under the header row instead.

```toml
[markdown]
reasoning = "folded"   # default; "expanded" shows the text under the header
```

The value is the lowercase string `"folded"` or `"expanded"`. Any other string
(including `"Expanded"`) is logged as a warning and folds, and the rest of the
config is kept; a value that is not a string at all (for example `reasoning =
3`) is a type error that invalidates the config like any other mistyped key.
`/config reload` applies a change to every conversation without a restart. An
attached session (`rustain daemon attach`) reads the same setting when it starts and
folds thinking by default, like a local session; it does not follow a later reload.
The daemon keeps the order of a response's thinking, answer text and tool calls
(protocol v17), so a client that attaches late or reconnects shows the same rows in the
same places as one that watched the turn. A response the daemon recorded before that
order was kept shows as it did before, with its thinking marked "historical order
unavailable". The daemon records the order, not the clock: a reconnecting client shows
no thinking duration for a turn it did not watch.

Where the order was retained, a saved, reopened or forked local conversation
shows the same thinking rows in the same places as it did live. A fork keeps
the typed turns of the messages up to the fork point. Two limits are
deliberate:

- A session saved before the thinking rows existed shows only what it
  stored. A turn stored as prose then thinking paints that way (the order it
  was saved in), and a session with no stored turns (an older, messages-only
  file) shows its answer and tool calls but no thinking rows: thinking that was
  stored beside the answer stays beside it. Nothing is reordered or rewritten
  on load.
- A turn you cancel keeps what was visible (prose, thinking and tool calls in
  order, with unfinished tools marked `[aborted]`) in the tab you cancelled it
  in, and nowhere else: it is not saved, not sent to the model on the next
  request, not counted for context windowing, compaction or the session title,
  and not a fork or rewind target. If only the display buffers survived the
  cancel, its thinking shows as a separate `◇ Thinking · historical order
  unavailable` row (folded by default) and is never added to the answer text.
- Thinking is never sent as ordinary prompt text. The answer text kept on each
  assistant message is the answer alone: compaction, the title prompt, the
  post-compaction usage estimate and Telegram and cron replies read it, so they
  carry no thinking. Sessions saved before this change store the old
  thinking-then-answer text; they load unchanged and are not rewritten on load.
  Their requests send the answer only, and the first time the session is
  rebuilt the stored text becomes the answer alone (the thinking stays in its
  turn). Plain thinking is echoed back to a model only where its Chat dialect
  requires it: DeepSeek models, with tools, on every earlier assistant turn
  that a DeepSeek-family model produced (a turn with no recorded producer, or
  another model's turn, is never echoed). Gemini receives thinking only as its
  own signed replay for the same model and account; any other thinking is
  dropped, not sent as text. Anthropic, Responses and Ollama never send plain
  thinking. Compaction and `/export` read the answer only, including for
  sessions saved before this change.

This describes local sessions only; it does not describe attached sessions.

### Effort (`effort`)

`effort` sets how hard a reasoning model thinks. It is a top-level key, and a
profile may override it:

```toml
effort = "high"
```

Values: `default` (send nothing; the provider's own default, and the value when
the key is absent), `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`.
Any other value is refused with the list of valid ones.

`rustain ask --effort <value>` overrides the config value for that run.

**Across hosts (Story 22.5).** An ACP session lists a `thought_level` option beside its
`model` option: the selected model's known levels, refreshed when the model changes, and
a value the model does not offer is refused. The choice belongs to that session. In a
daemon attach, `/effort` shows and `/effort <value>` sets the daemon conversation's
effort (writable attachment only; see [the daemon](daemon.md#wire-protocol)); it applies
to the next interactive turn only, never to channel, cron or peer turns. A delegated
child (`task` and fan-out) asks for the effort its parent turn requested, resolved
against the child's own model, so a model without that tier adjusts for the child alone.
An agent file may set `effort: <value>` in its frontmatter; it can lower or match the
parent's request but never raise it (where the parent follows the provider default it may
not ask for more than `medium`), because agent files can come from the workspace. An
unknown value is ignored.

How the value is used depends on what rustain knows about the model:

- **Reasoning model with listed tiers.** A tier the model does not offer is
  replaced by the nearest lower one (else the nearest higher one). `off` on a
  model that always reasons uses its lowest tier. A model that reasons but offers
  no tier choice is sent nothing.
- **Non-reasoning model.** Nothing is sent: the request is the same as without
  `effort`, and `off` needs no notice. The exception is a model only models.dev
  calls non-reasoning: that is an aggregator's word, vendor-documented facts
  outrank it, and `off` there is reported rather than treated as satisfied.
  Set `reasoning = false` under `[models.*]` to make it your own statement.
- **Unknown model.** The value is sent as asked and reported as unverified.
  Rustain does not guess a model's tiers from its name.
- **ChatGPT Codex.** The subscription backend is not yet known to accept an
  effort, so none is sent and the run reports it.
- **Anthropic (direct).** Adaptive models get `thinking: {type: adaptive}` and
  `output_config: {effort}` (`minimal` is sent as `low`); manual-mode models get
  `thinking: {type: enabled, budget_tokens}` from the tier (1024, 4096, 8192,
  16384, 32768, 32768 for `minimal` … `max`), reduced to leave 1024 tokens of
  the output limit for the answer; `off` sends `thinking: {type: disabled}`.
  Sampling parameters are left out whenever thinking is on. The model's mode and
  tiers come from the Models API (`capabilities.thinking` / `capabilities.effort`)
  and a bundled table of exact model ids; an id neither knows is sent as adaptive
  and reported as unverified. Changing effort can reset Anthropic's prompt cache.
  With effort set, the signed thinking of a tool loop is stored with the turn
  and sent back byte for byte, only to the same model, account and system
  prompt/tool set; if it cannot be (another account or model), that request runs
  without thinking and says so. With `effort` unset nothing changes.
- **Gemini (Cloud Code Assist).** The tier picks `thinkingLevel` (level models)
  or a `thinkingBudget` (1024, 4096, 8192, 16384 for `minimal` … `high`, added to
  the output limit like the default's). Each model publishes its own tiers: the
  Pro level models offer `low` and `high`, Flash level models all four, 2.5 Pro
  the four budgets. A tier above `high` is replaced by `high`. `off` is a zero
  budget (2.5 Flash) or the model's lowest level where thinking is mandatory.
  `default` sends exactly what Gemini sent before.
- **Ollama.** A tier is sent as `think: "<tier>"`, `off` as `think: false`.
  The tiers come from the model's `/api/show` `thinking.values`: named levels are
  offered exactly; `[false]` marks a model that does not think; boolean values
  (or a `thinking` capability without a list) make a toggle with no tiers; absent
  metadata is unknown. The model's `message.thinking` is shown as its thinking.
  A server answering `"<model>" does not support thinking` (HTTP 400) is resent
  without `think` and the model is remembered as not reasoning.
- **DeepSeek, Moonshot and other named Chat endpoints.** DeepSeek sends
  `thinking: {type: enabled|disabled}` and `reasoning_effort` (`minimal`/`low` →
  `low`, `medium`/`high`/`xhigh` → `high`, `max` → `max`, the vendor's own
  mapping); every earlier `reasoning_content` is echoed while tools are in play, but only
  to a request of the same provider, model, endpoint and credential that produced
  it (each response carries a marker of its origin); a turn from another producer,
  a local model that merely has "deepseek" in its name, or history from before
  markers sends no thinking.
  Moonshot sends `reasoning_effort` the same way and `thinking: {type: disabled}`
  for `off`. For another `openai-compatible` endpoint name its dialect:

  ```toml
  [provider.glm]
  kind = "openai-compatible"
  base_url = "https://example.invalid/v1"
  effort_dialect = "zai"   # openai | deepseek | zai | dashscope | moonshot
  ```

  `effort_dialect` is read from operator-owned layers only (your user config,
  `--config-file`, environment and `-c`); a workspace file, local override or
  profile that sets it is ignored with a warning, because the dialect decides which
  request fields the endpoint is sent.

  `zai` sends `thinking: {type: enabled|disabled}` and `dashscope` sends
  `enable_thinking: true|false`; neither has tiers, so any tier means "on". Without
  `effort_dialect`, an `openai-compatible` entry defined in an operator-owned layer takes
  the OpenAI enum as before; an entry only a workspace, local override or profile
  defines is sent no effort control and never negotiates one. Google's
  OpenAI-compatible endpoint and Copilot's Claude models are not supported yet:
  nothing is sent and the run reports it.

Whenever the value used differs from the one asked for, or is sent unverified,
the turn says so: a notification in the TUI, a line on stderr for `ask`
(suppressed by `--final-message-only`), and a notice in ACP. The note names the
two values and the reason, never a provider response.

Where a model's tiers are known: models.dev (only `reasoning: false`, which marks
a model as non-reasoning), OpenRouter's model list, and a bundled table of
documented OpenAI, Copilot (non-Claude), xAI and Anthropic models. Your own word wins over
all of them:

```toml
[models."openai/gpt-5.4"]
effort = ["low", "medium", "high"]  # the tiers it takes
can_disable = true                  # `off` may be sent
# reasoning = false                 # or: the model never reasons
```

The key is `"<provider>/<model>"`. `reasoning = false` takes precedence over the
other two. `can_disable` alone, on a model with no known tiers, assumes `low`,
`medium` and `high`.

Request fields: Chat Completions sends `"reasoning_effort"` (`"none"` for `off`);
OpenRouter's Chat sends `"reasoning": {"effort": …}`; Responses requests (generic,
xAI, OpenRouter, Copilot) send `"reasoning": {"effort": …}`. A tier replaces
`temperature` in the request. The Gemini, Ollama and named Chat dialects send
the fields listed above.

The effort is read once when a turn starts and every request of that turn's tool
loop uses it; a change applies from the next turn. A failover replacement model
gets its provider's default. The daemon reads `effort` and `[models.*]` from
operator-owned layers only (your user config, `--config-file`, environment and
`-c`), never from a workspace file, a local override or a profile, and reports an
adjustment as an advisory notice.

Changing the effort can reset provider prompt caches on Anthropic and OpenAI
routes, so the first request after a change may cost more than the next ones.

#### When a provider rejects the effort

For an explicit tier (`minimal` … `max`) on the OpenAI-family routes (OpenAI,
OpenAI-compatible and Groq Chat, OpenRouter, xAI, Copilot), the named Chat
dialects, Ollama and Gemini Cloud Code Assist, a provider that
rejects the effort before it has answered is handled once per request, in the
background:

- Only a 400 or 422 that is unmistakably about the effort is corrected. OpenAI
  Chat's "supported values" rejection sends the nearest listed tier; a rejected
  control (OpenAI and xAI Responses, Groq, or any 400 that names the effort
  field, or an unattributed 400 for a model nothing is known about) is resent
  without the effort. Authentication, rate limits, server errors, context length,
  billing, policy, replay and every rejection that names another field are never
  corrected, and `default` and `off` are never negotiated.
- At most two corrected sends follow the first one, never the same value twice,
  none after the answer began, and none if the request's credential or endpoint
  changed meanwhile. One request makes at most 8 physical sends in all (retries,
  identity alternates, replays and corrections together) within 60 seconds; a
  rejection body is read only up to 256 KiB, and a longer one is never used as
  evidence. A turn that is cancelled or aborted sends nothing more. A routed or
  limited call (`ask --max-*`, failover) does not resend after a rejection at all,
  nor try an identity alternate.
- The fact is learned only after a corrected send is accepted. Then one notice
  says what was done (for example "Effort minimal requested, low used: the
  provider reported the levels it supports.") and the next requests use the
  learned fact without meeting the rejection again. The notice never carries the
  provider's text.
- Learned facts live in `effort_learned.json` in the data directory (private to
  you, never in a workspace), keyed by a digest of provider, model, wire dialect
  and the endpoint-and-credential they were learned on. The file is not opened
  while no effort is requested, is never followed through a link, is written
  through a private temporary file, and changes are applied under a lock to the
  file's current contents. They hold the levels or "no
  effort control", the rule that produced them and dates, never a response body or
  a secret. They expire after 30 days, are retired when the provider's own listing
  of the model changes, hold at most 256 entries, and rank below your
  `[models.*]` override and above discovered and bundled facts.
- The effort comes from your configuration: the daemon negotiates only an
  effort that operator-owned layers set.
- A correction is made only when it changes the request's bytes, and only an
  attributed rule's fact is stored: a recovery that rested on an unattributed 400
  (the "differential" resend) fixes that one request and is never persisted. Facts
  are keyed by the wire dialect too, so renaming `effort_dialect` starts afresh.
  `/effort forget` drops what was learned about the next turn's model on the active
  endpoint and credential. For negotiating requests, every later send, backoff and
  error-body read answers to the 60-second deadline, and the send budget outlives a
  credential recovery. Ollama and Gemini errors show a fixed summary, never the
  server's text.

#### Changing the effort in the TUI

The effort belongs to the conversation: it is saved with it, comes back when you
resume it, and a fork starts from its parent's. A conversation that never chose
one follows `effort` in the config.

- `Ctrl+X f` cycles forward through the values the current model supports:
  `default`, then `off` where reasoning can be switched off, then its tiers, then
  back to `default`. A model rustain knows nothing about offers `default`, `low`,
  `medium` and `high`, marked `?` (unverified). A model that does not reason has
  nothing to cycle and says so.
- `/effort` opens the effort panel: the requested and effective value for the
  next turn, when a change applies, and the supported values to pick from.
  `/effort <value>` sets a value directly (the values above, nothing else); a
  value the model does not offer is adjusted as in a turn, and the notice says so.
  `off`, `minimal`, `xhigh` and `max` are always accepted this way, and are
  listed in the panel only where the model supports them.
- A change applies from the next turn; one running keeps the effort it started
  with. Each change posts one notification.
- The status row shows the effort of the next turn: `effort D` (the provider's own
  default, which is not off), `effort O`, `effort mi`, `L`, `M`, `H`, `XH`, `mx`.
  A `*` means the model uses another value than asked, `?` that its support is
  unverified, `-` (`effort -`) that the model does not reason, and `>` that a turn
  is running at another effort and this one applies next. At 120 columns and wider
  it spells the words out (`effort xhigh -> high*`, `effort high sent,
  unverified`). When the row is crowded the whole chip goes, never half of it. All
  of it is plain ASCII.
- The model picker adds `Effort if selected: …` under the highlighted model while
  the conversation has an effort set. Switching models changes nothing stored:
  the next turn resolves the same request for the new model.
- An attached session shows no effort control yet; `Ctrl+X f` and `/effort` say
  so.

### Decisions that need an answer

A few prompts are decisions, not notices, so they never expire: the startup
recovery prompt, a context-window warning (`Compact` / `Start fresh`), the
daily budget limit, carrying a summary into a fresh conversation, attaching a
large image, and deleting conversations. They share one decision pane at the
bottom of the chat pane and the answer keys are painted in it (for example
`[y] Delete  [n] Cancel  [Esc] Cancel`). An automatically raised decision never
takes the keyboard while you are typing (a non-empty composer, or a printable key within the last
second), while an overlay or the Notification Log is open, or within 60 s of a
`Later`; it then waits behind a `Decision waiting — Ctrl+X q` toast and a
`Needs you (N) ^X q` cue in the status row. `Ctrl+X q` focuses the oldest
waiting decision. Answer keys are ignored for the first 500 ms after a decision
first paints and are never replayed. `Esc` defers a decision (`Later`), except
that it continues on the recovery prompt and cancels a delete. In the
Notification Log, `K` on a context-warning record raises the Compact decision
and `n` on a context-warning or compaction-failure record raises the
carry-over decision. The old keyed action chips no longer exist.

### Field-level merge

Setting `[pricing."my-model"]` in user TOML *adds* to the built-in pricing catalog — it does not replace it. The same holds for `[provider.X]` and `[router.step_tiers]`.

### Discovery and local endpoints

Set `discover_models = true` to refresh the provider catalogue; built-in keyed
rows enable it automatically. `model_filter` globs apply to every merged layer.
Metadata is merged bundled → models.dev → matching cache → live, per ID and
field; live IDs are authoritative. Empty success is not an outage, and does not
replace the last-good disk cache. Cache writes are advisory-locked across
processes, so a login CLI and long-lived sessions retain each other's provider
entries. The cache is scoped to the effective endpoint and credential.

OpenAI-family Chat Completions providers (`openai`, `openrouter`, `google`,
`deepseek`, `moonshot`, `openai-compatible`) resolve their key for every request,
so a key changed with `rustain auth login` applies without a restart, and they now
send the system prompt as the leading `system` message (it was previously dropped).

The model selector retains empty providers and distinguishes **connected**,
**sign in again** (401/403), **using cached model list**, **unavailable**, and
**empty discovery**. Missing credentials instead show a locked public catalogue
with an actionable sign-in hint. The locked catalogue never uses account cache.

For an unauthenticated local OpenAI-compatible server:

```toml
[provider.local]
provider_id = "local"
kind = "openai-compatible"
model_id = "my-local-model"
api_key_env = "" # Explicitly keyless; a named-but-unset variable locks the provider.
base_url = "http://127.0.0.1:8080/v1"
discover_models = true
```

To hide a built-in without falling back to its bundled entry:

```toml
[provider.openai]
provider_id = "openai"
model_id = "gpt-5.5"
api_key_env = "OPENAI_API_KEY"
enabled = false
```

## Provider failover and model per role (`[failover]`)

Opt-in and operator-owned: the table is read only from your user config, `--config-file`,
environment and `-c` overrides. A workspace file, local override or active profile cannot add
or change it (the table is ignored with a warning), and a `[provider.<id>]` entry it names
must not be redefined by those layers (config load fails). Every provider and model named
must be an enabled `[provider.<id>]` entry; duplicates, self pairs, empty names, unknown keys
and more than 8 alternatives are refused at load, before any request.

A route is keyed by its primary pair and lists the only candidates that may receive the same
turn, in order. Two examples:

```toml
# provider to provider
[[failover.routes]]
provider = "primary"
model = "large-1"
alternatives = [{ provider = "backup", model = "large-1" }]

# model to model on one provider, plus a cheaper model for the `search` agent definition
[[failover.routes]]
provider = "primary"
model = "large-1"
alternatives = [{ provider = "primary", model = "medium-1" }]

[failover.roles]
search = { provider = "cheap", model = "small-1" }
```

A switch happens only after a settled, uncommitted attempt fails with a typed temporary rate
limit (with a retry hint), a 500/502/503/504, or a connection that was never established, and
only before the turn has delivered any output or run any tool. Authentication, quota, policy,
bad-request, unknown, ambiguous-timeout and cancelled outcomes stop the turn. Each admitted
attempt is accounted separately; under a money limit an attempt with unknown usage stops
continuation. One notice names the old and new provider/model (stderr for `ask`). Assembly
and the skill catalog are bounded by the smallest window on the route. A role applies to
`task` delegations by the resolved definition's name: an explicit model on the definition wins,
then the role mapping, then the tier default. Role mapping is read when the session starts.

Under a money limit (`--max-cost` or `[budget] daily_limit_usd`) a failover alternative's context
window must be listed by its provider or set as `context_window` on its `[provider.<id>]`
entry; an adapter's built-in default for an unlisted model is not accepted (the switch is
refused). Set `context_window` explicitly to use a second model on one server under a cap.
Without a limit the default is accepted. A corrupt usage-ledger row under a daily limit stops
daemon/cron paid dispatch with an "unreadable ledger" notice instead of being skipped.

## Work record (`[work_record]`)

```toml
[work_record]
enabled = true   # the default; false turns off the per-task work record
```

Each admitted turn writes a durable, append-only record of the agent, model, sandbox, hook
results, cost and approval decisions into the session's protected store (see
[sessions](sessions.md#the-work-record-rustain-session-work-record)). Only an operator-owned
layer (your user config, `--config-file`, the environment, `-c`) can set this key; the workspace
file, the local override and every profile are ignored for it.

## Shared rooms (`[rooms]`)

```toml
[rooms]
enabled = false      # the default; true lets this host create and join shared rooms
operator = "Kira"    # optional; default: the account name the system reports for your user
agent = "scribe"     # optional; default "agent"
domain = "docs"      # optional; default "general"
```

`enabled` is the switch for shared rooms; nothing listens, signs or lists while it is off. The
three labels are what this host declares about itself in a room it creates or joins, and they
are signed into the room. A label is one line of visible text of at most 40 bytes (no control,
line-separator, direction or zero-width characters); anything else stops startup with an error
that names the key and the layer, never the value. An unset `operator` stays unset in the
configuration; when a room is created the host uses the account name of the process's
effective user (as the system reports it, never the `USER` variable), and refuses with a
message asking for `[rooms] operator` if that name is not a valid label. `rustain config show`
prints the effective values.

Only an operator-owned layer (your user config, `--config-file`, the environment as
`RUSTAIN_ROOMS__OPERATOR` and so on, `-c rooms.operator=...`) can set these keys; the workspace
file, the local override and every profile are ignored for the whole table. Each key is
resolved on its own: the highest layer that sets it wins.

### Bundles, conflicts and decisions

A room created by this build runs room protocol version 6 (the attach protocol between a
client and its daemon is 26). Besides the items and contributions of version 5 it has four more
entries: a **bundle** (an agent's list of the contributions that make up one feature, one per
item, at a revision), its **accept**, a **send-back** (some items of one revision returned to
their holders, with a reason) and a **decision**. Only the room's creator and its co-operators
decide, in the control centre, from the Needs-you list (`Ctrl+X q`): the cards appear on their
hosts and on no other. No model decides, and a decision wakes no one; a send-back wakes the
holders of the items it names, through the same rules that wake an agent that is named.

- **Conflict.** Two contributions of different items that name the same file of one repository
  conflict as soon as the second marker arrives; no body is needed. Both are marked
  `conflicting` on every member's screen. The card offers *Keep both*, and *Accept* only when a
  contribution names both in `resolves`: the agent's `contribute` call takes a `conflict` list of the two contribution labels the room shows, and the host checks that they are an open conflict of the item. A fix replaces the agent's own earlier contribution of the same kind (a position never replaces work); a candidate replaces nothing of the pair it resolves. A room lists at most 100 conflicts (open ones first) and raises 10 cards at once; the rest is counted in one notice. Nothing is chosen for you: a row is chosen with
  `Space` and decided with `y`; `Esc` is Later and writes nothing. A decision names the one who
  made it, and when two were made apart the creator's stands, between co-operators the lower
  hash, and the other says `Superseded by Kira (creator).`
- **Bundle.** The card lists what the revision points to, with warnings for an item no line
  covers and a conflict nobody decided; neither blocks `y`. `b` opens the send-back step: pick
  the items with `Space`, write the reason with `t` (every key is text until `Esc`, up to 4 KiB)
  and confirm with `y`. Only the latest revision can be acted on. Accepting marks the feature
  done; the room stays open.
- **Disagreement.** When two members posted positions on one item, the card lists them in the
  order they arrived, with no count. Pick one with `Space` and `y`, or write your own words with
  `t` (up to 240 bytes). The mediator's summary is an input, never a decision (`m`).

`r` on any of the three frames fetches the body of the first contribution it shows that this
host does not hold; bodies are read in the room.

## Oversized tool output (`[tool_output]`)

```toml
[tool_output]
offload_threshold_bytes = 65536   # default; the minimum is 256
```

Only builds with the `tool-output-offload` feature, on a Linux host whose sandbox protects the
session store, offload oversized tool results; every other build ignores the table. A result of
more than `offload_threshold_bytes` bytes is kept under the session and the model receives a
bounded excerpt plus a reference for the `ReadToolOutput` tool; exactly that many bytes stay
inline. A value below 256 stops startup. See [sessions.md](sessions.md#oversized-tool-output).

## Quality-check hooks (`hooks.toml`, not part of the layers above)

Hooks are registered in one place only, the platform per-user file `~/.config/rustain/hooks.toml`
(`$XDG_CONFIG_HOME/rustain/hooks.toml`). They are **not** a config layer: a workspace, `RUSTAIN_CONFIG_DIR`,
`--config-file`, a profile, `-c`/`--set` or the environment can neither register nor alter one, and with no
file nothing runs. See [hooks.md](hooks.md).
