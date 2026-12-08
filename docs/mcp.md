# MCP (Model Context Protocol) Integration

Story 9.1 ships the foundational MCP infrastructure: configuration parsing, client lifecycle, and composite toolset adapter.

For per-turn tool exposure (how many of your N MCP tools the model sees on each request), see [docs/profiles.md §`[tools]` table](./profiles.md#tools-table--top-level-config-story-94) and ADR-09-01 v2.2.

## Protocol version

Rustain prefers MCP **2026-07-28** on stdio and Streamable HTTP and uses
`server/discover` before listing tools. A responsive older server can negotiate
the legacy `initialize` flow on the same connection. Silent servers are still
subject to the 10-second connect-and-list budget and the 5-second doctor probe.
`rustain --version` reports the preferred revision, not the revision negotiated
with an individual server. There is no protocol-version setting.

Modern HTTP does not require a session ID or a separate event stream. If an
HTTP request is interrupted or a legacy session expires, rustain does not
automatically replay the invocation. Check whether it took effect before
retrying on a fresh connection.

## Supported Transports

| Transport | Status | Notes |
|---|---|---|
| **stdio** | supported | Story 9.1. The server is a child process; `tasks/*` (durable MCP tasks) work only here. |
| **Streamable HTTP** | supported | Story 9.9. `transport = "http"` / `"type": "http"` plus a `url`. |
| **SSE** (legacy) | ⛔ rejected, permanently | ADR-06-08. The MCP spec deprecated it on 2025-03-26. Servers show `Unsupported` with guidance to use a proxy such as `mcp-proxy`, or to update the server to Streamable HTTP. |

⚑ **Streamable HTTP's SSE *response stream* is not the rejected SSE *transport*.**
Streamable HTTP replies over `text/event-stream` by specification, and rustain's
dependency tree contains an SSE parser for exactly that reason. The transport
ADR-06-08 rejects is the **legacy SSE transport** — a separate endpoint pair
(`GET /sse` for events plus a distinct POST endpoint). Enabling Streamable HTTP
does not resurrect it, and `transport = "sse"` still lands in `Unsupported`.

### HTTP servers

`url` supports `$VAR` / `${VAR}` expansion exactly like `command`, `args` and
`env`, with the same refusal: a `url` that references a variable the
application owns (a provider or channel credential, a configured `api_key_env`
name, an A2A peer's `auth` name, or any
`RUSTAIN_MCP_HTTP_AUTH_TOKEN*` name) is refused before that name is looked up,
in the profile and in `.claude/mcp.json` alike. Other references in the same
field may still be read and are discarded with it. That server is not connected
and its status row says the reference was refused. `command` is **optional** for
an `http` entry.

A static bearer token can be supplied through the environment (no OAuth — the
client sends the token verbatim and never negotiates):

- `RUSTAIN_MCP_HTTP_AUTH_TOKEN_<SERVER>` — per server, where `<SERVER>` is the
  server id upper-cased with every non-alphanumeric character replaced by `_`
  (`remote-ci` → `RUSTAIN_MCP_HTTP_AUTH_TOKEN_REMOTE_CI`).
- `RUSTAIN_MCP_HTTP_AUTH_TOKEN` — process-wide fallback.

Supply the bare credential: rustain sends it as `Authorization: Bearer <token>`.

⛔ A static token is attached **only to a server defined in the operator
profile** (`[tools.config.mcp.<server>]`). A server from `.claude/mcp.json`, or
one forwarded by an ACP client, never receives it, even when its id matches a
profile server; define the server in the profile and remove or rename the
workspace entry with the same id to use a static token. When two
profile HTTP servers have ids that map to the same variable (`a-b` and `a_b`),
both read that one token and a startup notice names them.

A plaintext `http://` URL pointed at a **non-loopback** host warns once per
server and then connects anyway (warn-and-allow): the traffic and any auth token
are unencrypted. Loopback URLs and `https://` URLs are silent.

**Unanchored outbound HTTPS trusts the operating system store.** MCP uses
`rustls-platform-verifier`; LLM providers, self-update, models-dev, profile
installation and unanchored A2A use reqwest 0.12 with native roots. Corporate
CAs therefore apply to both paths. Both use rustls + ring, installed explicitly
before MCP constructs its client. Operator-anchored A2A still disables built-in
roots and trusts only the supplied anchor. The optional `telegram` feature also
enables Mozilla roots through teloxide (native ∪ Mozilla); C-2 owns that choice.

**Durable MCP tasks require stdio.** Rustain enables the tasks extension only
for a stdio server when both peers support it and the session can track durable
tasks. A remote task result over HTTP is refused; ordinary HTTP tool results
continue to work.

### OAuth for loopback servers (opt-in `mcp-oauth` cargo feature)

Not in `default` and not in any release build. With `--features mcp-oauth`
rustain can authorize and reuse a grant for an **operator-approved,
numeric-loopback** Streamable HTTP server (Story 23.11, ADR-23-11-01, D-77).
Public-network resource, issuer and browser endpoints are not supported and no
setting enables them. Everything fails closed: a refusal never falls back to a
static, anonymous or other credential.

- **Approval.** The operator writes `<data dir>/mcp-oauth/approvals.toml`
  (0600, inside the private subtree, version 1) with one `[[server]]` entry per
  server id: `profile`, the absolute `config_object` (the profile file that
  defines `[tools.config.mcp.<id>]`), its `entry_digest` (print it with
  `rustain mcp-oauth digest <id>`), and the exact `https://127.0.0.1:<port>/…`
  URLs for `resource`, `prm_url`, `issuer`, `issuer_metadata_url`,
  `authorization_endpoint` and `token_endpoint`, plus the pre-registered public
  `client_id`, `scopes`, a distinct `redirect_path` (`/callback/…`), `iss_mode`
  (`advertised` or `absent`), the pinned `trust_anchor` PEM, an optional
  `handoff` program and `refresh = true` only for an issuer with independently
  evidenced refresh rotation and replay detection. DNS names (including
  `localhost`), non-loopback hosts, userinfo, queries, dot segments and plain
  `http` are refused.
- **Authority first.** Before any credential is read or any request is sent the
  effective definition must be the approved one: a profile entry of that id from
  that profile and config object whose raw entry digests to the approved value.
  A workspace or ACP-forwarded definition of an approved id or destination is
  refused, not given the static token.
- **Credential order** for an approved server: per-server static bearer, shared
  static bearer, then the stored grant. Remove a static token deliberately to use
  the grant.
- **Sign-in** is `rustain mcp-oauth login <id>`, an interactive foreground
  terminal action only; never at startup, on a 401, headless, in ACP or the
  daemon. The authorization URL reaches the operator-trusted `handoff` program on
  its stdin with an empty environment; without one sign-in is refused.
  `rustain mcp-oauth status [id]` and `probe <id> [--call tool]` show state and
  exercise the credential.
- **Storage** is `<data dir>/mcp-oauth/{grants,staging,lease}`, separate from
  sessions and provider credentials, 0700/0600, denied to tool and stdio
  children through the sandbox deny set. Storage and use are refused unless the
  sandbox is enforced and the subtree cannot be read through any writable root.
- **Responses that echo the bearer** (a tool result or a `tools/list`) are
  rejected whole before anything is cached, shown or sent to a model.

Qualification against an independent resource/authorization-server pair has not
been established; the shipped witnesses use a same-author loopback fixture.

## Configuration Layers

MCP servers are configured in two places (workspace wins on name collision):

1. **Workspace** — `.claude/mcp.json` (Claude Code format). ⚠ The top-level key
   is `mcpServers`, not `servers`:
   ```json
   {
     "mcpServers": {
       "postgres": {
         "command": "mcp-server-postgres",
         "args": ["--connection-string", "$DATABASE_URL"]
       },
       "remote": {
         "type": "http",
         "url": "https://mcp.example.com/mcp"
       }
     }
   }
   ```
   The `remote` entry carries **no `command`**, which is the shape Claude Code
   writes and is legal. ⚑ Before Story 9.9 that entry made the *whole file* fail
   to parse (`missing field \`command\``) and the error was swallowed into
   `~/.rustain/rustain.log` — so a single HTTP entry silently removed every MCP
   server in the file, healthy stdio ones included. A malformed entry now
   degrades on its own: its siblings load, and the bad entry's failure shows up
   in the adapter status panel when the connection is attempted. A file that
   cannot be parsed at all yields zero MCP servers **plus a warning notice in
   the UI**, and never stops rustain from starting.

2. **Profile TOML** — `~/.config/rustain/<profile>.toml`:
   ```toml
   [tools]
   adapter = "composite"

   [tools.config.mcp.postgres]
   transport = "stdio"
   command = "mcp-server-postgres"
   args = ["--connection-string", "$DATABASE_URL"]
   persistent = false

   [tools.config.mcp.remote]
   transport = "http"
   url = "${MCP_REMOTE_URL}"
   ```

## Environment Variable Interpolation

Both `$VAR` and `${VAR}` are expanded from the rustain process environment at spawn time. Unknown variables are preserved literally and a warning is logged.

## Security Considerations

MCP stdio servers inherit rustain's working directory and environment (minus rustain's own credentials, Q-6). On Linux with Landlock ABI 3+ (Story 23.1) each server, and everything it starts, runs under the session's sandbox ceiling: it can read what you can read except rustain's credential store and `[sandbox].deny_read`, write only inside the workspace, temp and cache directories and `[sandbox].writable_roots`, and keeps network access, in every permission mode; from Landlock ABI 6 it cannot signal processes outside the sandbox or reach abstract Unix sockets. Services reachable over Unix socket files (D-Bus, tmux, Docker, X11) still act outside the sandbox on its behalf. A server that cannot be confined fails to start. Each server runs in its own session and process group (no controlling terminal); shutdown stops the group (wrapper descendants included) while the server is alive. A terminal Ctrl+C no longer reaches servers directly: the TUI's shutdown, and `rustain acp` on SIGINT or SIGTERM, stop them. With `[sandbox].adapter = "noop"`, without Landlock, or on macOS and Windows, servers run unconfined.

## Adapter Status Panel

Press `Ctrl+X, A` to view MCP server health. Connected servers show tool counts; failed servers display error reasons.

## Domain Catalog Shape

For the domain catalog shape (`ToolDescriptor`) and delta semantics (`CatalogDelta`), see [docs/adapter-composition.md §Capability Registry](./adapter-composition.md#capability-registry).

## Invoking MCP Tools

MCP tools are surfaced to the LLM with canonical `mcp__<server>__<tool>` naming per ADR-06-08. For example, `mcp__postgres__query` invokes the `query` tool on the `postgres` server. The display layer renders this as `[postgres] query` but the canonical form is used in the conversation log, LLM context, and permission chain.

Server-side input validation is authoritative (epics.md:3644). rustain forwards the LLM's `tool_use` input to the MCP server verbatim — the server is the source of truth for schema validation. Arguments are propagated as-is; users should be aware that sensitive data in MCP tool calls is visible to the MCP server.

Non-text content blocks (images, embedded resources, audio) are rendered as bracketed placeholders (`[image: <mime>]`, `[resource: <uri>]`) in v0. Full multi-modal rendering is deferred.

## Discovering Tools with `@MCP/`

Type `@MCP/` in the input box to see all available MCP tools grouped by server. The dropdown:
- Groups tools by server (in profile declaration order)
- Shows `[server] tool-name` for each entry
- Filters case-insensitively by tool name or description as you type after `@MCP/`
- Inserts the canonical `mcp__<server>__<tool>` form on selection

Type `@` then `MCP/` to activate. Press `Tab` or `Enter` to select, `Esc` to dismiss.

## Permissions for MCP Tools

MCP tool permission gating works through the same `permission_chain` as built-in tools:

- **Workspace restriction does NOT apply** to MCP tools (epics.md:3640) — the file-path extractor only matches built-in `Read`/`Write`/`Edit`.
- **`read_only_hint` controls Plan mode eligibility** (ADR-06-08 + ADR-06-10): MCP tools with `annotations.read_only_hint == true` are classified as `Safe` risk, which Plan mode auto-allows. Tools without the hint (or with `read_only_hint == false`) are `Elevated` and denied in Plan mode.
- **`Always for [server]` scope** binds to the canonical `mcp__<server>` identifier (not the bare server name), preventing future skill or built-in name collisions.

## Excluding Built-in Tools

Set `include_builtin = false` in `[tools.config]` to expose only MCP tools to the LLM:

```toml
[tools]
adapter = "composite"

[tools.config]
include_builtin = false

[tools.config.mcp.postgres]
transport = "stdio"
command = "mcp-server-postgres"
```

When zero MCP servers are connected and `include_builtin = false`, the tool catalog is empty. If no MCP servers are configured at all, the profile resolver falls back to `builtin-full` (the `include_builtin` flag is ignored in the fallback path).

## Refreshing the Catalog

On modern connections, rustain subscribes to tool-list updates when the server
advertises support. Older servers can still send `notifications/tools/list_changed`.
An update re-fetches `tools/list` and refreshes autocomplete and the status panel.

For servers that don't emit the notification, tool lists are cached at connection time and can be refreshed by restarting the server session (future: slash-command refresh per DG 2.6).

## Troubleshooting

- **"connection failed after 5 attempts"** — stdio: check the server command is
  in `$PATH` and executable. HTTP: check the server is running and the `url` is
  right. The retry envelope is five attempts at 1s, 2s, 4s, 8s and 16s; there is
  no mid-session reconnect for any transport (`DF-9-9-NO-LIVE-DISCONNECT-DETECT`).
- **"unsupported transport"** — SSE only. Use `mcp-proxy`, or update the server
  to Streamable HTTP and set `transport = "http"` with a `url`. ⛔ Do not upgrade
  a server that already speaks Streamable HTTP — that is supported.
- **"MCP server configuration error"** — the entry contradicts itself:
  `transport = "http"` with no `url` (or an unparseable one), or
  `transport = "stdio"` with no `command`. Only that entry is affected.
- **"MCP HTTP transport failed (auth required)"** — the server answered `401`.
  If the server is defined in the operator profile, set
  `RUSTAIN_MCP_HTTP_AUTH_TOKEN_<SERVER>` (see *HTTP servers* above). A server
  from `.claude/mcp.json` or an ACP client never receives a static token: define
  it in the operator profile and remove or rename the workspace entry with the
  same id. The diagnostic does not repeat the server's raw challenge or the credential.
- **"MCP tasks require the stdio transport"** — the server returned a durable
  task over HTTP. Run that server over stdio to use durable tasks.
- **"composite adapter but no MCP servers"** — The profile was auto-rewritten to `builtin-full`. Add `[tools.config.mcp.*]` tables or create `.claude/mcp.json`.

## Daemon

`rustain daemon` composes the same MCP servers as the TUI under one rule: the
profile's **own** tools adapter must be `composite` (a non-composite profile, and the
composite the daemon substitutes to host A2A peers, carry no MCP servers). Servers
come from the profile and `<workspace>/.claude/mcp.json` as resolved when the daemon
starts; there is **no reload** (restart the daemon) and **no mid-session reconnect**
(a server that dies after connecting stays listed until restart). Children inherit the
daemon's full environment plus the server's `env`, run as the daemon's user in the
workspace under the sandbox ceiling (Linux: writes only inside the workspace, temp and
cache directories; see the README "Sandbox" section), and write stderr to the daemon log. MCP tools follow the
daemon's headless approval policy (an attached writer reviews each call; unattended,
only tools whose server-declared `read_only` hint is set run; the hint is
self-declared by the server). Peer-tier attachments receive no MCP connection status,
and the plaintext-`http` notice names the server's scheme, host and port only (never
path, query or credentials), in the TUI and the daemon.

## Related

- [Adapter Composition](adapter-composition.md#capability-registry) — Capability Registry and CPA trait integration (Story 9.3a)
