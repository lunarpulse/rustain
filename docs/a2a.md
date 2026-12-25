# A2A AgentCard discovery

Rustain discovers allowlisted A2A peers and registers their AgentCard skills in the internal capability inventory (Story 17.4a), and serves its own signed card plus a task lifecycle to allowlisted callers (`--serve-a2a`, and the daemon's inbound path). A2A skills still do not appear in the LLM-facing `@` dropdown; § Task lifecycle below is the authority on what a caller can invoke.

A2A is off by default for `cargo install`. **Published release assets up to and including `v0.1.3` do not contain it; `v0.2.0` and later do** (Story 19.5); source builds need `--features a2a`:

```bash
cargo build --features a2a
```

## Paired conversation is a separate path

The paired peer conversation uses the peer transport and a confirmed pairing,
not this HTTP A2A roster or its `/team send` task lifecycle. An A2A allowlist
entry does not enable it. It is default-off and governed by each daemon
operator's user profile; see [paired conversation policy](daemon.md#paired-conversation-policy)
and [`peer send`](p2p.md#paired-conversation). Its receipts describe mailbox
and provider milestones, not an A2A task result. The writer TUI provides
conversation and held-message screens for this separate path. It shows the operator's own
sends and their receipts, and, to the attached writer only, one Stage line and one notice
per outcome for what a local agent sent (no text). A peer's interrupt
cancels the running step only where the receiving host's profile permits it.

## Workspace configuration

Create `.rustain/a2a.json` in the workspace:

```json
{
  "agents": {
    "security-peer": {
      "url": "https://agent.example"
    },
    "verified-ci": {
      "url": "https://ci.example",
      "pinnedKey": {
        "alg": "EdDSA",
        "x": "Pii06SUCwAi0D_BTTOeCsD5XSSrjqFqw0nXF8STr14w",
        "kid": "ci-key-2026"
      }
    },
    "remote-reviewer": {
      "url": "https://reviewer.example",
      "caCert": "certs/reviewer-ca.pem"
    }
  }
}
```

For a peer ID the user profile lists, the profile entry is used whole: its URL, `auth` (credential variable name), `pinned_key`, `ca_cert` and `allow_v1`. A workspace entry with the same ID is ignored (one notice says so when it names a different value), so a repository can neither repoint a profile peer, send its credential elsewhere, nor change its pin or anchor (see "Talking to A2A 1.0 peers"). A workspace-only peer keeps its own URL and pin; it never inherits a profile credential or anchor, and it has **no credential at all**: an `auth` member in a workspace entry is never read (one fixed-text notice says so, naming no alias or value). A credential is used only for an alias your user profile lists. Peer IDs must be non-empty and cannot contain `__`, which is reserved by the `a2a::<peer>::<skill>` capability name.

Profile configuration uses the active profile's tools config:

```toml
[tools.config.a2a.security-peer]
url = "https://agent.example"

[tools.config.a2a.verified-ci]
url = "https://ci.example"

[tools.config.a2a.verified-ci.pinned_key]
alg = "EdDSA"
x = "Pii06SUCwAi0D_BTTOeCsD5XSSrjqFqw0nXF8STr14w"
kid = "ci-key-2026"

[tools.config.a2a.remote-reviewer]
url = "https://reviewer.example"
auth = "RUSTAIN_REVIEWER_API_KEY"
ca_cert = "certs/reviewer-ca.pem"
```

If peers are configured but the binary was built without `a2a`, startup fails loudly instead of silently omitting them.

## Reaching a credentialed peer across a network boundary

Two optional roster fields let a rustain process — not `curl` — reach a peer that
demands TLS and an API key. They are independent: either may be used alone.

| Key | Value | Meaning |
|---|---|---|
| `auth` | env var **name** | The variable holding this peer's API key. The key itself never lives in the file, and the roster is safe to commit |
| `caCert` / `ca_cert` | path to a PEM file | The trust anchor this peer's server certificate must chain to |

### `auth` — the client credential

The value is a **variable name**, exactly like the listener's `apiKeyEnv`, and it is set in your **user profile only** (`[tools.config.a2a.<alias>] auth`): a workspace `.rustain/a2a.json` is a file a cloned repository can write, and a name it chose would send that variable's value to a URL it chose. The
variable is read **on every outbound JSON-RPC call**, so exporting it after
rustain starts works, and rotating it takes effect on the next send without a
restart.

The key is sent as `x-api-key`, on `POST` only. The AgentCard fetch is
**unauthenticated** — the served card is the document that explains how to get
past the gate, so gating it would gate the instructions.

**The credential is sent only to the origin your roster `url` names** — scheme,
host and port. An AgentCard decides where the JSON-RPC request goes, and a card
is written by the peer; without this bound, a card naming another host would
collect your key. If a peer's card advertises a different origin, the send is
refused and nothing is sent. So a credentialed peer's server must advertise an
authority equal to your roster `url` (the card's endpoint is built from the
server's `advertisedHost`).

### `caCert` — the trust anchor

In `.rustain/a2a.json` a relative path is resolved against the directory that file
was found in — **not** against `.rustain/` itself, so `"certs/ca.pem"` means
`<workspace>/certs/ca.pem`. In your user profile a relative `ca_cert` is resolved
against the profile's own directory (D-133), never the checkout, whose files a
repository controls. An absolute path is used as given.

Parsing never touches the file — a roster loads whether or not the anchor
exists. The client then reads it **once, at startup**, when the peer is
composed: a missing or unparseable anchor is kept as that peer's refusal, and
every send to it fails with the `<alias>'s pinned anchor could not be loaded: …`
form. Repairing or replacing the file therefore takes effect **only after a
restart**, like any other roster change.

`caCert` requires an `https` roster `url`. A plain-HTTP (loopback) peer never
performs a TLS handshake, so an anchor there could never be consulted — the
roster refuses to load that combination and says so, rather than silently
ignoring your trust setting.

An anchored peer's client trusts **only** that anchor. The platform root store is
switched off for it, so a public CA mis-issuance cannot impersonate that peer. A
peer without `caCert` is unchanged and keeps the system trust store.

This is **anchor validation**, not certificate fingerprint pinning: rustain
installs the file's certificates as roots and validates the presented chain
against them. Two certificate shapes therefore work, and one that looks like it
should does not.

**Form 1 — a private CA that issues the server's certificate.** Commands as run
on OpenSSL 3.5.5:

```bash
# The anchor you put in caCert
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -keyout ca.key -out ca.pem -days 3650 -subj /CN=rustain-peer-ca \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign"

# The certificate the peer's server presents
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -keyout server.key -out server.csr -subj /CN=peer.example
printf 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:peer.example\n' > ext.cnf
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -out server.pem \
  -days 825 -extfile ext.cnf
openssl verify -CAfile ca.pem server.pem      # -> server.pem: OK
```

**Form 2 — a non-CA self-signed certificate, pinned as its own anchor.** The
`-addext` line is the load-bearing part:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -keyout leaf.key -out leaf.pem -days 365 -subj /CN=localhost \
  -addext "basicConstraints=critical,CA:FALSE" \
  -addext "subjectAltName=DNS:localhost" \
  -addext "extendedKeyUsage=serverAuth"
```

⚠ **`openssl req -x509` without that line emits `CA:TRUE`** (verified on OpenSSL
3.5.5), and a `CA:TRUE` certificate presented as a server's own certificate is
**refused** — rustain reports that the peer presents a CA certificate as its
server certificate. Add `basicConstraints=critical,CA:FALSE`, or use form 1.

⚠ **An expired anchor is still trusted.** A trust anchor's own validity period is
not checked (RFC 5280 §6.1.1 leaves it optional and the verifier here omits it),
so an expired CA keeps validating leaves it issued. The server's *own*
certificate is checked normally. Rotate anchors on a calendar, not on an error
message.

A **certificate fixed on the server** recovers without a rustain restart: while
a peer's card is unresolved, rustain retries the AgentCard fetch in the
background (see [Peers that start late](#peers-that-start-late)) and the anchor
is re-checked on every attempt, so a leaf that now chains to the configured CA
is accepted and one that still does not stays refused. Only a **local** change
(the `caCert` file, or the roster entry) needs a restart.

### When it refuses

Each failure names one trust decision, because each has a different fix:

| Rendered | What to change |
|---|---|
| `no credential for <alias>: set the env var named in its auth field` | export the variable your `auth` field names |
| `no credential configured for <alias>: add an auth field naming the env var that holds its key` | the peer wants a key and your roster entry has no `auth` field |
| `<alias> rejected this credential` | either side — a wrong key here, or a revoked grant there |
| `<alias>'s card sends requests to another host; its credential is only sent to <origin>` | the peer's `advertisedHost`, or your roster `url` |
| `<alias>'s certificate does not match the pinned anchor` | the wrong file in `caCert`, or a certificate not issued under it |
| `<alias>'s certificate has expired or is not yet valid` | the peer's certificate, or a clock on either host |
| `<alias>'s certificate is not valid for its roster address` | the certificate's SAN, or the host in your roster `url` |
| `<alias> presents a CA certificate as its server certificate` | the peer's certificate shape — see form 2 above |
| `<alias>'s pinned anchor could not be loaded: <reason>` | the `caCert` path or its contents; the reason names both |

There is still **no** mutual TLS: rustain presents a bearer secret, never a client
certificate (`DF-18-1-MTLS`).

## Sending to configured peers from the TUI

### Peers that start late

A configured peer that is offline, not ready, or serving an invalid card at
startup is retried automatically by the same process (daemon or standalone). The
first retry comes 1 s after the failed attempt completes, then 2, 4, 8, 16 and
32 s, then every 60 s, one attempt per peer at a time, for as long as the card
is unresolved. Success stops the retries and announces the peer's catalog once;
dropping rustain stops them. Recovery only ever contacts the configured origin
(scheme, host and port): a redirect to, or an RPC endpoint on, another origin is
refused, and discovery requests carry no credential. Signature, pin and
TLS-anchor checks apply to every attempt. A send made while the card is still
missing is refused and not queued; send again once the peer is up. A local
`caCert` that cannot be loaded is not retried.

Peer entries are loaded once when rustain starts. After adding, removing, or changing an entry in `.rustain/a2a.json` or the active profile, restart rustain; `/team send` does not re-read configuration or discover a second source of truth.

Address one or more roster IDs as a comma list, optionally preceded by a semantic type, followed by the message body:

```text
/team send security-peer,remote-reviewer review the authentication changes
/team send --type consultation security-peer,remote-reviewer compare the old and new authentication code
```

For story distribution, place `--stories` after the optional sender-local `--subject`:

```text
/team send --type story_assignment [--subject <label>] --stories <key>[=<alias>],… <aliases> <body>
/team send --type story_assignment --stories S1,S2=jun-dev,S3=tom-dev jun-dev,tom-dev Sprint stories
/team send --type scope_change --stories S7-09=jun-dev,S7-07 jun-dev,tom-dev Sprint 7 scope change
```

A key is 1–32 ASCII characters from `A–Z a–z 0–9 . _ -`, starting with a letter or digit. A send lists 1–64 unique keys. A bare key has no holder; `KEY=ALIAS` states a holder who must be addressed by that send, with an alias of at most 256 UTF-8 bytes. Both `--type story_assignment` and `--type scope_change` accept this option. Agent proposals carry no stories.

Both rails use the same refusals (the parser appends `. Use: …`):
- `'--stories' needs '--type story_assignment' or '--type scope_change'`
- `Missing story list after '/team send --stories'`
- `story key '<key>' is not valid: 1–32 characters from A–Z a–z 0–9 . _ -, starting with a letter or digit`
- `story key '<key>' is listed twice`
- `a send lists at most 64 stories`
- `story '<key>' is assigned to '<alias>', who is not addressed by this send`
- `story '<key>' is assigned to an alias longer than 256 bytes`

A refusal records no action, creates no recipient rows, and sends no `message/send` request.

Every listed ID must be a configured, distinct, non-empty roster ID. An empty segment, duplicate, unknown ID, or missing body refuses the whole action before network I/O and writes no journal row. A roster ID containing `,` is therefore not addressable by this verb.

The optional leading `--type <type>` accepts `consultation`, `story_assignment`, `design_update`, `status_request`, `bug_report`, `scope_change`, `architecture_update` or `retro_request`. It uses the existing A2A `message_type` metadata carrier for every recipient; the answering host stores the parsed type on the received item, including after sender-consent approval, so journal replay preserves it. The old untyped form is unchanged. An unknown operator token refuses the entire action by name with the valid vocabulary before any network I/O or journal write; this is distinct from the incoming-wire unknown-type fallback.

Inherited outer whitespace trimming is unchanged. Interior spaces, tabs, newlines and code snippets remain verbatim; the parser consumes the type/recipient prefix by token position, not by searching for repeated words in the body.

The action creates one stable, keyless `Info` block containing one logical summary line: `Send · <type> · <alias> <label> · …`, with recipients in the order typed. The type segment is omitted when unknown; the line wraps rather than truncates. Each recipient settles independently at its **first** `message/send` answer: `● delivered` means that answer carried a non-empty recipient item ID; `✗ declined` is a send-time rejection (including a `-32040` policy refusal); `⚠ unreachable` names a send that did not land. Unreachable causes and asked-a-question explanations appear as Warning notices, and the retrospective note appears once as an Info notice, rather than as extra recipient lines. Other labels include `sending…`, `awaiting their approval` (`auth-required` without an item), `accepted — this peer keeps no item id`, `no usable answer — '/team board' shows whether it arrived`, and `not sent — this host could not record the attempt`. The recipient's `server.admission` defaults to `deny`, so an unconfigured recipient declines a team message.

There is exactly one `message/send` attempt per recipient and no automatic retry or queue. To send again, re-type `/team send` with the recipients you choose; the block has no retry control. A recipient with an item ID is delivered even when its first answer is `auth-required`: this rail does not poll or cancel that task. An item-less `input-required` triggers a single-turn `tasks/cancel`; if that cleanup fails or its answer is not `canceled`, the row says `no usable answer` rather than claiming cancellation. A peer that answers with an A2A Message instead of a task, and no item ID, is `accepted — this peer keeps no item id`.

Each recipient is journaled independently. A request that may leave the host records `dispatched` before its POST; a delivered or accepted answer adds `accepted`; a proved rejection (including JSON-RPC `-32040`), a connection that never opened, or a post-dispatch credential/trust-anchor refusal adds `refused`; and an approval-needed or no-usable-answer row (including a timeout, HTTP or other JSON-RPC error, or unreadable answer after dispatch) remains dispatch-only. A pre-I/O refusal writes one outbound `refused` row and no `dispatched` row. If durable dispatch recording fails, nothing is sent and no row is written. An accepted answer contributes a content hash, not stored reply text; a decline stores its sanitized reason. `/team send` never renders a peer reply and never materializes an `a2a-peer` node in the Agents panel. FR169 replies use `/team thread` as the later answer channel.

`/team send` is available in both the interactive TUI and an attached trusted-local writer session. The attached client sends it through the daemon's already-composed A2A runtime; it creates no client egress. Read-only and Peer-tier attachments are refused. The headless twin is `rustain team send`, below. A roster entry supplies client credentials for a non-loopback peer through its `auth` and `caCert` fields — see [Reaching a credentialed peer across a network boundary](#reaching-a-credentialed-peer-across-a-network-boundary).

### Sending to story holders (Story 19.23)

For any message type, `--holders-of` replaces the alias token; the body starts
immediately after its comma-separated key list:

```text
/team send [--type <type>] [--subject <label>] --holders-of <key>[,<key>…] <text…>
/team send --type design_update --holders-of S7-04,S7-06 Updated payment flow: 2-step to 3-step
```

Keys use the same grammar as `--stories`: 1–64 unique keys, each 1–32 ASCII
characters from `A–Z a–z 0–9 . _ -`, starting with a letter or digit. The two
options cannot be combined. This is an operator-typed selector; agent proposals
carry no selector. It is not an option on the headless `rustain team send` command.

The sending host reads one journal snapshot and considers both its own latest
story-holder statements and each sender principal's latest live, readable list
that names the key. Removed and retracted received lists do not participate;
an unreadable list does not supersede a readable one. Both `story_assignment`
and `scope_change` carry story lists. An earlier list becomes eligible again
when its newer replacement is removed.

A received holder resolves only through its pinned identity to exactly one
current roster entry, never through its alias text. This host's own earlier
holder resolves through the recorded identity/ownership binding, including an
alias rename. Every statement for a key must agree on the same roster alias;
otherwise the entire send refuses before any journal write or network request.
Recipients are deduplicated in first-key order; each receives its selected keys
in selector order. An attached client never resolves holders locally: the daemon
that owns the journal does so.
For a selected send, the origin-only `TeamSendStarted.recipients` field supplies
the resolved aliases before indexed settlements arrive, so the attached sender
initializes the same one-line summary as a plain send. It is empty and omitted
for sends without `--holders-of`, preserving their start-frame bytes.

Both rails use these refusals (parser refusals also append `. Use: …`):

| Case | Refusal |
|---|---|
| Missing key list | `Missing story list after '/team send --holders-of'` |
| Combined options | `'--holders-of' cannot be combined with '--stories'` |
| No statement | `no story list on this host names '<key>'` |
| No holder | `story '<key>' is assigned to no one` |
| This host | `story '<key>' is assigned to you` |
| Unpinned member | `story '<key>' is assigned to '<alias>' without a pinned identity; address them by alias` |
| No matching roster entry | `no roster entry here matches the holder of story '<key>'` |
| Several roster entries | `the holder of story '<key>' matches more than one roster entry: <a>, <b>` |
| Unreadable holder | `the holder of story '<key>' is not readable by this build` |
| Disagreement | `story '<key>' has different holders in different senders' lists; address recipients by alias` |
| Unreadable journal | `story holders cannot be read from this host's journal` |

On the attached rail the unreadable-journal refusal arrives as a daemon error
(the host's own failure); every other refusal arrives as a malformed request.
Invalid, duplicate and excessive keys use the same grammar refusals as
`--stories`. Decoded attached frames are revalidated too: a selector cannot
accompany explicit recipients or a story list. Repeated aliases, including in a
raw frame without a selector, refuse with
`Invalid or duplicate peer id in '/team send'`.

Only the keys that selected a recipient are disclosed to that recipient under
`x-rustain-selected-for`, for example `{"stories":["S7-06"]}`. It is never sent
on a follow-up and is separate from `x-rustain-stories`: a selection does not
enter story-holder folds or status holdings. An absent carrier leaves old sends
unchanged. A malformed carrier does not refuse the message; the recipient stores
only its unreadable state, not the raw metadata.

The card names the sender: `Nina selected you for story S7-06`, or the compact
`Nina selected you for 3 stories`. View shows every key, for example
`Nina selected you for stories S7-04, S7-06`, wrapped without truncation.
Unreadable or future selection forms show
`story selection not readable by this build`. The name is the same sanitized
sender name used by that surface's header. No carrier means no host-generated
selection line; body text cannot forge it.

**The selection is the sending host's statement; it starts no work and grants
nothing.** Arrival, View and Acknowledge do not select context or start a model
turn. A received `design_update` offers `[a] Acknowledge`, a receipt only, not
acceptance. To compare with the current implementation, choose `[u] Use as
context`, then start an ordinary local turn; the peer-tainted body is treated as
untrusted context and the answer stays in your transcript. Nothing is sent back
silently. To ask the sender, explicitly send
`/team send --type consultation <sender-alias> <question…>`; read the ordinary
consultation reply through the existing reply/thread flow.


### `rustain team send`

```text
rustain team send [--type <type>] [--subject <label>] [--stories <key>[=<alias>],…] <peer-id>[,<peer-id>…] <text…>
```

Start the recipient, configure `.rustain/a2a.json`, then start `rustain daemon start`
in the sender workspace. The CLI attaches as a one-shot trusted-local writer and
submits the existing `TeamSend` frame. It does not compose another A2A runtime or
open the send journal. If another client holds the writer slot, use `/team send`
in that session or detach it before retrying; the CLI never steals the slot.
Taking a free slot is a normal writer handoff, including notice drain and replay
of pending cards; this one-shot client ignores unrelated frames. The CLI keeps the
writer slot until every recipient settles, so a TUI attaching meanwhile is
read-only; interrupt the CLI after the action ID appears to free the slot.

Flags must precede the peer list. Every token after peers is body, even `--help`
or `--type`; multiple body arguments join with one space, while a single quoted
body preserves internal spaces, newlines and Unicode. The daemon validates the
roster, cached cards and send policy. `--stories` requires `--type story_assignment`
or `--type scope_change`.

Exit **0** means every recipient was delivered, accepted without an item, or is
awaiting approval. Exit **1** means a refusal, incomplete wait, protocol fault or
at least one other outcome; exit **2** means invalid arguments, before attach.
Rows use the same renderer as `/team send`. On acceptance the command prints the
action ID: interrupting stops only the CLI wait, not the daemon-owned send.
Inspect the rest with `/team board --action <id>`. A lost connection after submission
does not prove nothing was sent. No timeout is imposed: a settlement whose journal
append fails is not published, so interrupt the wait and inspect the board.

### Model delegation and A2A input-required (Story 19.18b)

The model's `a2a__<peer>__<skill>` tool can answer an A2A peer's in-band
clarification question. An `input-required` result is a successful tool result,
not a refusal: the node is tainted and parks as **awaiting your answer**. The
pretty-printed result contains `state: "input-required"`, the raw remote `task`,
`instructions`, and a host-minted opaque `continue` handle. The task stays open;
no `tasks/cancel` is sent just because the peer asked a question.

Call the same peer's tool again with `"continue": "<handle>"` and a non-empty
`"message": "<answer>"`. The answer uses the parked transport, a fresh
`messageId`, the remote `taskId`, and its `contextId` when known. Its reply
capability is presented only when that remote task id is the transport's own
bound message id. A terminal answer settles the same local node; another
question mints a new handle.

Handles are single-use and bound to the peer. An unknown or used handle is
refused as `continuation handle is unknown or already used`; another peer's
tool refuses it as `continuation handle belongs to another peer` without
consuming it. A present, non-null `continue` that is not a non-empty string is
refused as `continue must be a non-empty string` (a `null` value is an ordinary
first send). Missing/empty answer text is refused as
`continuing a remote task needs a message`. These refusals send no request,
write no journal row and leave the node untouched. Handles never appear in
the wire message.

The question survives the originating turn ending or being interrupted: while
parked, its owner observes the **node** token and Kill, not that tool call's
token. Cancelling the node removes the handle and sends `tasks/cancel` for the
remote task. A confirmed `canceled` answer is journaled as such; transport
failure or another state is explicitly `remote task cancel was not confirmed`,
never claimed as remote cancellation. A question that arrives as the active
call is cancelled or the node is killed, or that cannot be parked or delivered,
is never left open: it is cancelled the same way. There is no TTL and no
restart durability.

`auth-required` remains distinct: it asks for credentials or a decision on the
peer's side, which an in-band answer cannot supply. The model rail cancels that
task and reports `remote agent requires authorization or a decision on its side
that this delegation cannot provide (task … cancelled)`. A failed cancel is an
error. This does not change `/team send`: that single-turn verb still cancels
item-less `input-required` questions and has no human continuation verb.

### Agent-proposed messages (standalone and attached TUI)

With A2A egress configured, a model's own interactive turn can call
`propose_team_message` with `recipients`, `type` and `body`. Recipients must be
distinct configured aliases, the type must be one of the eight send types above,
and the body must contain 1–131,072 UTF-8 bytes. Control and directional-formatting
characters that could disguise the reviewed text are refused; tabs and newlines
remain literal. A refusal performs no peer I/O and records no send action.

Raising a proposal returns immediately. It queues the frozen aliases, type and
body for a decision frame; it does not send, start a timer, create a generic
tool-approval request or insert text into the composer. There is one pending proposal per
conversation. A second raise cannot replace it. Without an interactive approval
surface, the tool refuses rather than parking a draft for later delivery.

Open a proposal from the Needs-you list with `Ctrl+X q` if its frame did not
take focus. With an empty composer, **y** sends exactly that snapshot after the
frame's inert window, **r** opens frame-owned Review, and **n** dismisses it.
Enter never sends; Escape defers without deciding. A nonempty composer blocks Send.
In local Chat, Enter inspects the focused tool call without expanding the Stage;
`▸` marks that header and Tab reaches the calls in its expanded multi-tool turn.
The inspector supports `/` search, `n`/`N` matches, `w` wrap (on by default) and
`c` exact active-tab source copy. Terminal-safe display is not secret redaction:
arguments/results may contain secrets, and copy preserves original source bytes.
The UTF-8 copy limit is 8 MiB inclusive; larger sources report `Could not copy to the clipboard.`,
never a truncated copy. Copy confirmation is reviewable via Ctrl+X n even when
the sheet hides the toast. Attached sessions have no tool inspector or Stage
Inspect hint. Ctrl+R still opens composer history search.
Clearing or closing the conversation withdraws its draft without peer I/O.
Switching conversations never approves or retargets it.

Long recipient lists remain complete and scrollable, including at 60×16. Use
**PgUp/PgDn** to page the frame. Review is contained in the decision frame and
sends nothing; return from Review to the proposal before deciding. Switching
conversations never approves or retargets the proposal: the Needs-you list can
switch back to its originating conversation and open its frame.

YOLO, AutoEdit, session or saved tool grants, subagent auto-approval and selected
peer context never authorize this Send decision. Plan mode and carried agent or
skill restrictions still deny the tool; subagent, background, remote, cron and
channel routes cannot raise a proposal. The daemon does not carry custom-agent
selection or restrictions; this adds neither that carrier nor model inference to
NotifyAndAuto, which remains template-only. The model-facing capability is not a
new CLI command or a `describe` registry entry.

Human Send enters the same validated operator send path as `/team send`, with
the exact reviewed body, ordered recipients and type, and no subject or appended
conversation context. This host records two independent facts on dispatch,
disclosure and reply journal rows: **authorship** (`human-written`,
`agent-composed`, or `unknown`) and **send authorization** (`human-decided`,
`automatic`, or `unknown`). `/team log` appends `[agent-composed]` for
agent-composed text, then `[auto-sent]` only for automatic sends. Approved
proposals record `agent-composed` + `human-decided`, so they never gain
`[auto-sent]`; typed sends record `human-written` + `human-decided`.
Unknown facts add no label, and unknown future tokens remain readable as Unknown.

Outbound `message/send` carries both recorded facts in message metadata as
`x-rustain-authorship` and `x-rustain-send-authorization`; unknown facts omit
their keys. Recipients retain them across consent deferral and journal replay.
The trusted-local `/team log` received row and `/team view` item turns render
the same marks. The marks are the **sending host's report**, not independent
evidence about the person. An absent mark does not establish that a human
wrote or sent the message. Received log rows append the stored arrival alias
while keeping the peer column; View headers use that alias when present.

This adds no task-answer metadata or thread-read send authorization; thread
reads retain their existing reply-authorship field. Raw event projections omit
both facts on dispatch, disclosure and received-item rows. Raw reply events keep
authorship and omit send authorization. Peer-tier attach transcripts still omit
send authorization; trusted-local writers and read-only mirrors retain it.

For model delegation, `human-decided` means an operator-surface resolver
authorized the exact fingerprint-bound invocation, with its full input available
for review on that surface (Story 19.20c). It does not claim the input was read
or attest human presence. A policy-resolved invocation records `automatic`;
without a gate decision, send authorization is `unknown`. Proposal Send remains
a distinct per-proposal consent decision.

On protocol v7, only an authenticated TrustedLocal read-write attachment that
opts in to proposal decisions receives the daemon's card. The rich TUI opts in
after its attach acknowledgement; the line-based `--plain` client does not.
Read-only, Peer-only and plain attachments are not approval surfaces: a valid
raise without a capable writer returns the no-surface refusal without retaining
a new proposal. Pending proposals remain in memory across writer detach or
replacement and reappear with the same id when the next capable writer opts in;
a conversation reset, close or daemon restart withdraws them without sending.
They hold no turn lock, so peer turns and subsequent operator prompts can finish.
If all eight send slots are occupied, Send refuses without consuming the proposal:
the operator may explicitly retry. A full writer queue terminates that attachment
with an explicit protocol error while retaining the proposal for the next writer.
Proposal state and ids are sender-local, never journaled or exposed on the raw
event bus. Proposal tool arguments and results remain in internal conversation
history but are omitted from public event and transcript projections. These
attached proposal semantics do not close the full J10 journey,
recipient authorship carrier, or AD-1826's separate A2A version boundary.

### The send action, its record and the action board (Story 19.21)

A typed or untyped `/team send` is also one **send action**. After the whole action validates and **before** any recipient preflight, dispatch or POST, this host journals one sender-local action record: a host-minted id (`sa_…`, at most 16 characters), the addressed aliases in the order typed with the identity each resolved to, the semantic type, the optional label, and the body's hash and byte count — never the body and nothing derived from it. Each recipient's `dispatched` journal row carries that action's id and its position, and after every row a recipient's delivery path emits, its **typed settlement** (delivered with the item id, declined, unreachable with the complete cause, awaiting approval, accepted without an item, asked a question, no usable answer, not sent) is journaled before its label settles in the summary line. None of it is ever sent to a peer: no recipient can see or address the action id or the label, and there is no group identity, aggregate outcome or retry. If the record cannot be appended, nothing is sent and every recipient is labelled `not sent — this host could not record the attempt`. A settlement whose append fails after the recipient was reached is not shown and is never rewritten as `not sent`; the board reconciles it through the recipient's own item. `/team followup`, retract dispatches and model delegations record no action.

```text
/team send --type story_assignment --subject sprint-7 jun-dev,tom-dev,yuki-dev,nina-ux <stories…>
```

`--subject <label>` is an optional label **only you see**: one token of at most 64 characters, after `--type` and before the aliases. It is stored in the action record and shown on the board; it is never added to the message a recipient receives and is never derived from the body.

`/team board` reads, never pushes:

| Command | Shows |
|---|---|
| `/team board` | the peer item inventory (every roster peer's items correlated to your sends), headed `Peer item inventory · N rows` |
| `/team board <peer-id>` | one peer's items, uncapped |
| `/team board --last` | the board of your newest send action in this workspace journal |
| `/team board --action <id>` | the board of one recorded action |
| `/team board --actions` | every recorded action, newest first: id, type, age and addressed count |

An action board is headed by the type, the label (only when one was given) and `attempted <age> · <N> addressed`. `N` is the number of aliases the record froze — not the rows rendered and not how many have settled. Beneath it, one row per addressed alias in the order typed: `✓ acknowledged` (the recipient's own deliberate acknowledgement was reported), `● delivered`, `✗ declined`, `⚠ unreachable` (with the recorded cause on its own line), or a tokenless state in words (`sending…` while this process is still sending, `no outcome recorded` after an interruption or when another process sent it, `awaiting their approval`, `no usable answer`, `not sent — …`). There is no completion count, percentage or list of who has not answered. The recorded send-time outcome always wins; the board then asks each addressed peer that could change the answer (one `x-rustain-items/list` each, never the whole roster) and joins only the items that arrived through **this action's** dispatches, so an earlier send's acknowledgement is never shown as this one's. A recipient that was reached but whose read fails is never `⚠`, and a recipient whose peer binding changed since the send (a changed key, a removed alias) is not read at all and says so. A newer action never hides an older one's declines: `--action <id>` and `--actions` reach them. Refreshing is an explicit command; the board has a 500 ms refresh floor and does not poll. Attached trusted-local clients read these same daemon-owned action facts; a writer may send and a read-only observer may read the board.

On the receiving host, an opened `story_assignment` or `scope_change` item offers `[a] Acknowledge` to an attached writer while the item is `received`. Viewing it, discussing it, or an automatic reply never acknowledges it, and none of them selects the item as model context. Acknowledging records receipt, not acceptance.

A story relationship exists only when the sender explicitly supplies `--stories`: the sender journals indexed holders in its send-action record before contacting anyone, and each recipient records the readable `x-rustain-stories` list on its received item. A `story_assignment` or `scope_change` without a list proves receipt only; neither its body, subject, type, view nor acknowledgement establishes a story relationship. Every addressed recipient receives the **whole list**, including the sending host's aliases and actual peer pins for other holders (never alias-derived pseudonyms). `you: true` means this recipient host; other unpinned names are display-only, never resolved by alias text.

The arrival card and opened item show `8 stories, 2 assigned to you` (singular `1 story, 1 assigned to you`; zero uses `none assigned to you`). The opened item lists keys in manifest order as `S1`, `S2  assigned to you`, or `S3  assigned to <alias>`, followed by `other names are the sender's roster aliases` when a member is named. Unreadable or future lists say `story list not readable by this build`; future holders say `holder not readable by this build`. No list means no summary, even if the body imitates it. Removed items show no story block. Lines wrap without clipping at the 60-column floor.

The list is the sending host's statement; it starts no work and grants nothing. It changes no response mode, policy, context selection, capability, or acknowledgement transition. Acknowledgement remains receipt, not an Accept/Discuss verdict.

A `scope_change` list can release a story: `--stories S7-07` states that the sender
now assigns that key to no one, and the opened View reads
`S7-07  assigned to no one`. The bare-key rendering on `story_assignment` is
unchanged. “Deferred to Sprint 8” and its reason remain sender prose; rustain
does not model sprints, backlog moves, urgency or sender priority.

The sender's latest durable story statement wins across both list types.
Reassigning or releasing a key must also address its previous holder:
`story '<key>' was assigned to '<alias>' by your earlier send; address '<alias>' too, so the change is not silent`.
This compares current roster identities with the identity frozen by the earlier
send, not alias spelling. A member no longer present under any current roster
binding cannot be addressed and is exempt. A refusal appends no action, paints
no recipient rows and posts no `message/send`; unreadable story history is
refused rather than treated as empty. Read-then-append is not atomic: two
concurrent story sends from the same operator can race.

Act 6 uses ordinary sends: an assignment, a `scope_change` release notice to the
displaced holder, and a `scope_change` broadcast to everyone. Each remains an
independent send, not a group transaction.

A retract (`/team retract`) whose dispatch row cannot be journaled is not sent either: it renders `not sent — this host could not record the attempt` (a local fact: nothing is attributed to the peer).

If this host cannot read its own send journal, `/team board --last`, `--action <id>` and `--actions` read exactly `· this host could not read its send journal.` — never *no send action recorded*, which an unreadable journal cannot establish. For the same reason a `/team send` whose new action id cannot be checked against that journal is not sent: every recipient is labelled `not sent — this host could not record the attempt`, nothing is journaled or delivered, and the next send reads the journal again.

A board field wider than the block (a long alias or id) wraps at grapheme
boundaries using terminal-cell width, never byte/character clipping. The byte
bounds on peer- and operator-influenced text (alias and id fields 256 bytes,
ratified remedies 512) are disclosure bounds, not a width rule, and keep their
`…[truncated]` marker.

## Live daemon recipient rows

Daemon attachments use protocol **v16**. Continuously attached trusted-local
writers and read-only observers receive revisioned peer-row upserts and removals
only after successful persistence. Snapshot and live updates use the same row
identity; duplicate or older updates cannot restore a settled/deleted card.
Failed persistence restores the staged transcript, control metadata and revision.
Draft-ready, resolution, cancellation, queued/digest and RAP delivery, and
auto-response retraction use this boundary.

The pending card header takes its canonical type and policy-derived sender label
from host-owned control metadata, never from the peer body. Controller capability
is checked separately from saved placeholder text: an orphaned Drafting row keeps
its item address but has no live node-resolution target. Control metadata and
ordering revisions survive conversation persistence and trusted-local reattach.

The new operations and snapshot control targets are omitted for authenticated
Peer-tier attachments. The raw event projection also omits sender-local
`TeamSendActionRecorded`/`TeamSendRecipientSettled` events and strips the
additive action reference from legacy `RemoteEnvelopeDispatched`. Peer-reply
bodies (`PeerReplyObserved.content`) remain in the journal but are stripped from
raw-event fanout to every attachment; explicit thread views are origin-only.
This is not a blanket confidentiality guarantee for the legacy stream.
This local synchronization is not A2A reply push. The plain attach reader emits
addressed row-operation JSON, rather than presenting replacements as new replies.

### Attached operator commands (Stories 19.21 and 19.21c)

The attached client composes no A2A egress. It sends `/team send` to the daemon's already-composed runtime, preserving the parsed multiline body, type and sender-local subject; sends and `/team untrust` require a trusted-local read/write attachment. `/team board`, `/team status` and `/team thread <peer> <item-id>` are explicit daemon-side reads available to trusted-local read-only attachments. Peer-tier attachments are refused for all team commands. Board and thread text arrive in bounded request-correlated chunks and are applied only after an in-order sequence and explicit completion boundary. Send outcomes use the same one-line summary in their stable `team-send-N` Info block.

An unresolved `sending…` label remains visible when a recorded action's settlement cannot be published, including a `NotSent` outcome whose dispatch append and typed-settlement append both failed. The distinct action-record-failure branch has no action or settlement and may show visible `NotSent`. This matches standalone send-board behavior: the client does not invent a terminal outcome or add a timeout.

`/team followup <peer> <turn-id> <text…>` requires a trusted-local writer. It sends to exactly one peer with the reply link, human-written authorship and human-decided authorization; it creates no new send action, and its pending row settles without a `TeamSendStarted` frame. It shares the writer FIFO and the eight-send in-flight limit.

`/team retract <peer> <item-id>` also requires a trusted-local writer. Its FIFO-admitted preview raises the same armed/disarmed decision frame as standalone. Only an armed `y` confirms; `n` declines without detaching; `Esc` defers without deciding and `Ctrl+C` goes back. Reopen it from the Needs-you list with `Ctrl+X q`. The daemon retains the target and task privately: decisions name only the preview request and take that connection's current slot once. Stale, replaced, disarmed or saturated decisions never POST. Confirmation requires the current writer and one send permit. An accepted dispatch survives detach — including a confirmation still queued in the writer's FIFO when it detaches; the target is dropped once that queue drains, or at once when another writer attaches. It journals before the single retract POST, re-renders any remembered board without another list, then returns the standalone sentence to the origin connection only.

Thread reads and retract previews consume no send permit; threads remain readable while all eight sends are held. Thread views, retract cards and answers are never broadcast and never invoke a provider/model turn. All spawned work is daemon-owned and joined at shutdown. No board or thread is pushed or refreshed by a timer. Builds without an A2A runtime return a request-keyed refusal after the tier/write gates, before any retract target lookup.

## Reading a received item locally

**Updated 2026-10-09 (Story 19.19).** `/team view <item-id>` reads this host's
workspace journal, not the remote asker's journal or model history. It works in
attached writer/read-only sessions and standalone offline sessions. A
notify-and-auto arrival includes `Open: /team view <item-id>` when the response
has a journal-backed item. An attached recipient decision's **View item** action
opens its associated item; use `Ctrl+X q` to open a queued decision first.

The thread window (S-THREAD, Story 21.8) pins the explicitly opened item in one
frame on the shared modal stack, the same frame in the local TUI and in
`rustain daemon attach`. Its title is `Thread · <type>`; the item id, its
canonical type, current principal label, raw body-byte manifest and full
available body are scrollable, and the thread root remains separately
identified. The opened body appears once, not again in its chronological row.
Missing ids refuse with a warning notice and open nothing; removed bodies remain
unavailable. Unknown legacy types use a fixed disclosure, not body-derived type.

Bodies render as markdown by default, with links shown explicitly as
`label (url)`; `v` switches to Source. Control characters and bidi overrides
and isolates appear as visible escapes, not terminal controls. `c` copies the
opened item's original body, not the display escapes, up to 8 MiB. If no body
is available or the bound is exceeded, the window reports that instead.

`/` filters turns case-insensitively while retaining the identity and opened
item; Enter keeps the filter, and Esc clears it before backing out. When a
block is wider than the window, Enter opens its viewport: `h`/`l` and `0`/`$`
move across the block, and Esc or Ctrl+C returns to the thread.

In an attached session, Tab switches between the item and its node view, titled
`Thread · response`. When that response has an eligible queued draft decision,
`o` opens the Needs-you decision above the thread; closing it returns to the
node view. The node view itself has no Approve, Edit or Reject actions.

The window does not take over the keyboard: `Ctrl+X` (menu, help, notifications,
Needs-you list), `Ctrl+P` and `Ctrl+Q` work above it, `Esc` or `Ctrl+C` closes
it and returns to exactly what it covered, and keys it does not bind never reach
the composer, the transcript or a card. It never moves focus, the transcript or
the composer. Opening a second item retargets the one window.

Each local page reserves the root and opened item, deduplicated within the
50-turn/896-KiB bounds, then retains remaining turns chronologically. Bodies over
64 KiB and display-expanded turns over 448 KiB are withheld with metadata, not
silently clipped. `[p] Earlier` and `[l] Newer` deliberately read local journal
pages (painted only when such a page exists); `j`/`k`, `PgUp`/`PgDn`, `Ctrl+D`/`Ctrl+U`,
`g`/`G` and the wheel scroll within the page. The identity rows and the key rail
stay outside the scroll area, including the 60×16 floor. No read/page
acknowledges, sends, selects model context, contacts a peer or creates a model
request.

At a byte-saturated pinned page, root/linked-turn bodies can be unavailable on
that page while their metadata remains readable; the opened body stays pinned
and earlier/newer navigation advances actual linked turns within the same caps.

The attached writer's rail is generated from the same registry rows as the keys
and offers only what that item allows now (reply, discuss, busy, acknowledge,
accept, share status or retrospective, decline, leave out, use as context);
a key the rail does not show does nothing. Read-only observers cannot mutate;
offline (local) sessions show local-view-only controls. A peer draft's
approve/edit/reject decision belongs to the Needs-you decision frame, whose
**View item** opens this window.

Native confirmations stack above an open window, including the complete
proposed plan and its approval controls; closing or answering them returns to
the same window.

### Explicit item-backed model context

`/team context <item-id>` or `[u] Use as context` selects only that received
body, by its existing principal/item reference. It does not adopt the displayed
thread or replies. `[u] Stop using as context` and `/team context off <item-id>` remove
the reference prospectively, including when its content became unavailable.
An unselected id is a truthful no-op. Retracted text remains available with its
mark; removed or withheld content is unavailable.

Selections belong to the daemon's current process-lifetime conversation.
Writer/read-only handovers share them; detach does not reset them. `/clear`
and daemon restart do reset them, even when the restored conversation id is unchanged.
Reset is ordered after earlier operator turns and their committed output; the
socket remains available for permission responses while those turns finish.
Managed A2A/RAP turns likewise finish their queued tool-display fold before a
reset can be acknowledged, including turns with no emitted provider events.
History fences and context commands follow those earlier turns in the writer's
FIFO. Independent recipient actions remain available while a turn is composing.
Only a trusted-local writer may select/remove. Bare `/team context`
shows cached inventory to a writer or trusted-local reader without assembling
context or calling the model. All context forms require daemon attachment.

The next interactive turn resolves each currently selected body from the
current journal projection. Default local memory keeps its own 2000-token cap;
item data spends only the remaining shared 4096-token content-tier budget in
deterministic item-id order. Inventory distinguishes not-used-yet, full,
partial, skipped and unavailable entries, with last-use turn/cost. Selection
is not a promise the complete body fits. Included bodies are attributed
untrusted data and carry item-origin peer taint through the real tool gate.
They are not signed RAP summaries or persona/system instructions.
The Anthropic, OpenAI-compatible and Ollama adapters retain this attributed
prefix in the outgoing user message, without changing tool-message ordering.

Peer-display history stays visible but is excluded before ordinary
Interactive/Channel/Cron assembly and windowing can promote it into context.
Typed source lineage survives Turn migration and mirror rebuilds; known legacy
`PeerText` remains display-only. Authorized inbound response drafting still
receives its question and tools, isolated from the operator's tool buffer.
Channel, cron and another runtime do not consume these selections. Off is not
erasure of earlier consented or derived model history.

### Deterministic operator-dispatch capture

Story 19.19's committed `tests_tui/test_story_19_19_act2_consultation.py`
executes the consultation/Busy/pull/answer/restart/ordinary ADR Write/independent
notification/Ack/Discuss/context on-off path through real native clients.
Build an A2A release binary, then name that immutable executable explicitly:

```bash
RUSTAIN_TUI_BINARY=/absolute/path/to/built/release/rustain \
  tests_tui/.venv/bin/python -m pytest \
  tests_tui/test_story_19_19_act2_consultation.py::test_act2_consultation_adr_fanout \
  -p no:rerunfailures -n 0 --timeout=420 -v
```

Both 80-column and 130-column cases must run; zero selected tests or skips are
not capture evidence. Receipts retain actual product team-log milliseconds,
scene/driver hashes and binary identity. Opt-in SceneStub observations inspect
the complete decoded provider request without storing raw system text.
This is operator-approved dispatch, not the agent-mediated 19.26 journey.
Loopback shares a principal; native Normal-mode tool blocking is not proof of
differential taint enforcement or a nonexistent attached generic approval UI.


## Replying to a team message (FR169)

⚑ **Updated 2026-09-29 (Story 19.18).** A thread lives on the answering host: the
original `/team send` mints its root item there, a reply is a durable reply turn
there, and a follow-up is a new item there that names the turn it answers. The
asker pulls that host; there is no reverse `message/send`, push, notification,
background thread poll, or `tasks/get` reply channel.

Use the verb on the rail that holds its object:

- `/team reply <item-id> <text…>` is rail 4 only. It answers an item received
  on this host. Rail 3 refuses it because a recipient item needs a
  daemon-attached session.
- `/team reply --accept <item-id> [<text…>]` and
  `/team reply --discuss <item-id> <text…>` are rail 4 verdict replies on an
  item carrying a readable story list. Accept needs that item to name you as
  the holder of at least one story; its optional empty text becomes
  `Accepted.`. Discuss concerns requires text, including on a list that gives
  you no story. Standalone sessions keep the same daemon-attached-session
  refusal.
- `/team defer <item-id>` is rail 4 only. It records the fixed `Busy — defer
  30m` body as an independent human-written reply on this host. Standalone
  sessions refuse it; it does not resolve an answer card or select context.
- `/team ack <item-id>` is rail 4 only. It records receipt, not an answer.
  Standalone sessions refuse it; viewing or responding does not imply Ack.
- `/team thread <peer-id> <item-id>` and
  `/team followup <peer-id> <turn-id> <text…>` work on rails 3 and 4 through
  their session's A2A egress.
- `/team board <peer-id>` is the asker's discovery step: its correlated item
  row supplies the root item id to paste into `/team thread`.

`/team thread <peer-id> <item-id>` opens the shared thread window titled
`Thread · sent · <peer>`, initially showing `reading…`. A reply-arrival
`[Enter] Read thread` opens the same window. The bounded read includes the
credential disclosure, turn labels and marks; control and bidi characters are
made safe for display. A completion for a closed or retargeted window, another
origin or an older read is discarded, not inserted into the conversation.
Without an A2A runtime, a warning is shown and no thread window opens.

On a writer-access sent thread, `[x] Retract` is offered for this host's own
opened item when it is loaded and not already retracted. On an eligible
received-item thread, `[x] Retract auto-sent reply <HH:MM UTC>` targets its
newest retractable automatic reply. Both use the existing 21-6 confirmation
decision, not an immediate mutation; read-only and local-only item views do not
offer the action. The result appears in the matching thread's outcomes, or as a
notice when that thread is not on top.

In a local session, `Mission Control · Agents` (`Ctrl+X s`) paints
`[t] Open thread` right after `[Enter] Open` on a row this host delegated to a
peer over A2A. A row is offered only when its id names a peer and a task, the
peer is still a configured roster alias, the task is one of this host's own
dispatches to that peer, and this process saw that delegation submit the
message whose id the peer answered with as its task id. A server that minted
its own task id or answered with another task's id, a row recovered after a
restart, subagent rows and every other row get no hint, and `t` without the
hint does nothing. Offers are recomputed on each roster refresh without network
I/O. `t` re-checks the offer, reads the peer's item list once in this host's
scope and keeps the items whose task equals the row's task exactly:

- one item: `Thread · sent · <peer>` opens above Mission Control with the same
  content as `/team thread <peer> <item-id>`; `Esc` returns to
  `Mission Control · Agents` with the same row selected;
- no item: `<peer>'s host lists no item for this agent's task — nothing was
  opened`;
- several items: `<peer>'s host lists <n> items for this agent's task: <id>,
  <id> — open one with /team thread <peer> <item-id>` (list order, at most eight
  ids, never a pick, no thread read);
- a failed list read: `could not read <peer>'s items — <outcome>` in the peer
  outcome words (`unreachable`, `no usable answer — '/team board' shows whether
  it arrived`, …);
- an offer that no longer verifies: `this agent's thread can no longer be
  verified — nothing was opened`, with no request.

While the read is pending the rail shows `opening thread…`; moving the
selection, switching tab or closing Mission Control discards its result. A
result that arrives while another window covers Mission Control is discarded
too, without a window or a notice, and once Mission Control is back on top the
row offers `[t] Open thread` again; pressing it reads afresh. With a
thread window already open beneath Mission Control, `t` refuses with `a thread
window is already open beneath Mission Control — close it first`. Opening is a
read: no `message/send` or `tasks/*`, no dispatch row, no model turn, and the
composer is unchanged. The attached host keeps its Agents refusal. No Agents row
offers Reply to a received item; it stays where it is offered today (the
attached thread window, transcript peer rows, `/team view`).

A local sent thread, opened by `t` or `/team thread`, offers `[f] Follow up`
before `[x] Retract` on a writable tab when its read has an eligible turn. The
target is the newest one: an item turn this host sent that is neither removed
nor retracted, or an unretracted reply turn answering such an item of the same
thread; ids that disclosure sanitization would change never qualify (bidi and
other format characters do not change them and are visibly escaped when
painted), and nothing does unless the opened item itself qualifies. A model
delegation's dispatch row carries the hash of the text it delegated, so the
item a delegation sent is this host's own turn here. A window has one target;
answer any other turn with the typed `/team followup`. `f` opens a field owned
by the window with prompt `/team followup <peer> <turn-id> `, pre-filled
with text kept for this thread; Enter sends nonempty text, Esc or Ctrl+C clears
the field, and the composer is unchanged. At send a read-only tab refuses with
its read-only warning, and a window no longer showing that thread and target
answers `this thread changed since you opened the field — nothing was sent`;
both keep the text and send nothing. Otherwise the field closes and the send
takes the `/team followup` path (the same `team-send-N` block and journal rows)
while the window stays open. Its outcomes show `follow-up answering <turn-id> ·
<outcome>` in the existing peer outcome words, `sending…` first, then the
settled words (also an Info notice when that thread is not on top). The text is
kept for the next field after a refusal before sending, `declined`,
`unreachable`, a question this verb cannot answer, `no usable answer` or
`not sent`, and cleared after `delivered`,
`accepted — this peer keeps no item id` or `awaiting their approval`. A
settlement keeps its text only while it is still that thread's newest: text
kept for the thread, or a follow-up sent from it, after the failed one stays and
the late settlement's text is dropped. Nothing
is resent: after `no usable answer`, `/team board` shows whether the one request
arrived. The attached host has no `f`.

`/team reply` records a reply turn on the answering host. When the item's
pending peer-response card has a live process-owned controller, it resolves
that card as the operator's own answer (`WriteOwn`) and records one turn;
otherwise it records a direct turn without reviving the task. A later
`ResolvePeerDraft` for the same node in the same
process is an idempotent no-op; after restart it is refused as already settled.
On restart, turns and follow-up links are rebuilt from the journal; the waiting
node still fails, but the item remains answerable with `/team reply`.

On an attached consultation item, open the queued recipient decision with
`Ctrl+X q` and press `v` View item to open the item in the thread window.
`[b] Busy
— defer 30m` and `/team defer` use the same trusted-local writer/room-content
gate and journal-backed item lookup. Confirmation follows the durable append.
The pending real-answer card, draft buffer and waiting task remain unchanged;
there is no acknowledgement, deadline, timer, automatic retry or reverse send.
Another deliberate defer creates another fresh reply turn. Busy is also legal
while a live draft is composing.
Defer requires the `a2a` feature, just like the existing item-reply command;
a build without it refuses without recording an unservable turn.

Outside the thread window, `y/e/n/b` are ordinary input and Enter does not
implicitly answer the FIFO head. Approve, Edit, Reject and My own belong only to
the Needs-you recipient decision frame, not to the thread window. In an attached
item thread, `r` and `d` open a reply field owned by the window, with prompt
`/team reply <id> ` or `/team reply --discuss <id> `. Enter sends nonempty text
and closes the thread; Esc or Ctrl+C clears the field and returns to the thread.
A refused or already-settled reply keeps its text in the thread for the next
reply field. The composer is unchanged. Ctrl+D and Ctrl+U scroll the thread
body half a page. At the root Esc or Ctrl+C closes the window, never detaching
(detach is `Ctrl+X d` or `/detach`). Only unmodified lowercase Press events
invoke thread actions; Repeat, Release and modified action letters cannot mutate
the item.

On an architecture-update thread window, `[a] Acknowledge` records receipt and
`[d] Discuss` opens the reply field. Ack confirms
only after its durable append; a repeated/raced Ack reports already recorded
without another append. Its hint disappears after acknowledgement. It does not
resolve a pending answer or select model context.

On a readable story-list Item surface, `[d] Discuss concerns` opens the reply
field with the `/team reply --discuss <item-id> ` prompt. When the item names you
as a story's holder, `[y] Accept` records the same verdict as the typed accept form. A live
Drafting card offers neither verdict; a Ready draft is decided in the Needs-you
recipient decision frame (Approve/Edit/Reject/My own), never by the Accept key.
Settled items remain answerable from their View, including NotifyAndAuto items,
but no automatic verdict is produced. Verdicts are human-written,
human-decided reply turns: they never acknowledge the item, change its state,
or select context. A live answer card settles; without one, a direct turn is
appended. Later deliberate verdicts are new turns, not edits to earlier ones.
The asker's `/team thread` shows ` [verdict: accept]` or
` [verdict: discuss concerns]`; the local View shows `verdict: accept` or
`verdict: discuss concerns`. `/team log` keeps its generic reply row.

Action results carry their originating action and item/node target. Each pending
marker survives closing/reopening the reader until its own outcome; unrelated
completions cannot clear it. Outcomes appear in the matching thread and remain
available on reopening within the session's bounded outcome history. If that
thread is not on top, one ambient Info notice is also shown. Item-turn outcomes
show the recorded turn and pull-only disclosure; applied node actions without a
turn, settled no-ops and refusals remain distinct. Refused reply text remains in
the thread, not in the composer.

Reply-kind metadata is additive. Missing journal `kind` means Answer and
Answer omits the field; Defer uses `{"type":"defer","minutes":30}`. Served
turns keep structural `kind:"reply"` and add `replyKind:"defer"` with
`deferMinutes`. The sender's explicit thread read marks the responder alias
with `[defer <N>m — reported expectation]`; incoming valid intervals are
1–65,535 minutes, not local timer values. Future or malformed kinds/intervals
retain the body and render `[reply kind not recognised]`, never a peer-chosen
badge or a fabricated interval. Old readers retain the ordinary Busy body.

Verdicts use journal `kind: {"type":"accept"}` or `{"type":"discuss"}` and served
`replyKind:"accept"` or `"discuss"` with structural `kind:"reply"`. Extra journal
kind fields conservatively decode as Unknown without corrupting the record.
Older askers preserve the body and show `[reply kind not recognised]`.
Protocol v13 adds the optional verdict to `ReplyToRecipientItem`; an older daemon
would otherwise silently record an Answer, so the attach handshake refuses
mixed protocol versions.

The answering host records received items (including raw
`x-rustain-in-reply-to` links), reply turns, and the existing draft-resolution
row. The asker records a `PeerReplyObserved` row once for each peer turn it
first reads; its dispatch row carries the sent-content hash used for the
`you` label. A turn is `you` only when both its task id and content hash match
one of this asker's dispatches to that peer. All other item turns, including
ones whose dispatch row predates 19.18 and has no hash, render as
`another sender`.

Thread reads are side-effect free on the answering host and bounded to the root
plus the newest fitting turns: at most 50 turns, an 896 KiB response budget, and
a 448 KiB per-turn budget; an over-budget body is shown as withheld. Reply text
is limited to 65,536 bytes. The root is always present and `omittedBefore`
counts non-root turns. The rendered block is titled `thread · <alias> · <root>`;
it names only the configured peer alias, never a person.

### Thread access with API keys

`threadReads` in your user profile's `[tools.config.a2a_server]` is `"off"` by default or
`"credential-scoped"` to opt in (a workspace `server.threadReads` is ignored: a checkout must not widen thread reads for a shared key). An unknown value is treated as off and produces
a startup warning. The opt-in asserts that each peer has its own key; the host
cannot discover whether key holders share one. With the default, an API-key
caller that presents no item capability is refused before a thread lookup or
follow-up mutation. Loopback is always served, and the thread block discloses
its collapsed principal. Story
19.18c's per-item capability nonce (below) shipped the first follow-up
hardening row; Story 19.18d's per-peer credential binding (see
*Binding API keys to pinned peers*) is the next. `threadReads` governs unbound
API-key callers only: a key bound to a pinned peer reads that peer's own legacy
items' threads with `threadReads` off (a capability-bearing item still needs its
capability).

## Sharing status under your policy (Story 19.24)

For `status_request` messages handled by NotifyAndWait, the answering host
prepares a status preview once, at arrival. The member owns
`[interaction.defaults] status_detail_minimum` in `.rustain/a2a-interaction.toml`:

| Level | Shared fields |
|---|---|
| `none` | Nothing. This is the default when the key is absent. |
| `minimal` | Keys of stories this host currently holds. |
| `status` | Those keys plus receipt state: `received` or `acknowledged`. These are receipt facts, not work progress. |

An unrecognised level loads safely as `none`; the policy explainer names the raw
token. Held stories come from the latest readable received story lists per
sender naming the key with holder `You`; removed/retracted items are excluded.
Keys are deduplicated, in holding-item journal order, with at most 64 entries.
The newest holding item supplies the receipt state when senders share a key.

**Never reported at any level:**

- Conversation or transcript content and titles.
- Plans, tasks and their status.
- Files, diffs and paths.
- Tool, model or agent activity.
- Operator activity, idle/busy state and timestamps.
- Any other item's body, subject, sender, alias or pin, including who assigned a story.
- Consent, roster or policy contents beyond the member's own level name.

The request's body, subject and sender cannot select more fields. The statement
is the sharing host's report, not authenticated evidence of work or progress.

On the attached, focused status-request card, `[s] Share status` sends exactly
the stored preview; later assignments and policy changes do not expand it.
`[n] Decline` sends no status. Both are human-decided, agent-composed Status
reply turns, with at most one per item. `[r] Respond` still lets you write your
own Answer, and `[b] Busy — defer 30m` remains available.

Decline, sharing at `none`, and sharing when no stories are held are deliberately
indistinguishable on the wire (apart from ids): `status: {"stories":[]}` and
`No status shared.` No level or local reason is exposed. Non-empty replies use
`replyKind:"status"` with `status: {"level":"minimal","stories":[{"key":"S7-03"}]}`;
at `status`, each story also has `"state":"received"` or `"state":"acknowledged"`.
Withheld content also withholds the status object. Thread and item views mark
the result as status shared under the host's policy, or no status shared.

The requester's `/team board --action <action-id>` (or `--last`) is the report. It pulls the
thread of each row's latest action-correlated item through that row's bound
peer, using the existing reader and capability derivation. It counts only
replies to that item, not sibling or follow-up replies. The report therefore
depends on the same `server.threadReads`, peer-credential binding and per-item
capability rules described above/below; it does not bypass a refused or failed
read. Rows show shared keys and their source, limited-detail disclosure for
`minimal`, and any manually shared Answer as a quoted note. Empty status and
send-time decline show `no status shared` / `Source: —`; unanswered or Defer-only
rows show `awaiting reply` (with the reported defer expectation). Unknown or
withheld status shows `status not readable by this build`, never raw content.
If the peer omitted earlier turns and no served Status reply answers this item,
the row instead says `status not among the turns this peer served` / `Source: —`;
an Answer-only or empty served window cannot establish that no status was shared.
A row whose send never reached an item (sending, awaiting approval, a question
asked, accepted without an item, no usable answer, no outcome recorded, or an
unrecognised outcome), a failed read, unreachable and not sent keep their usual
board labels. There are no participation counts or story-progress aggregates.

The team norm `[team.overrides] status_detail_minimum` in `team-policy.toml`
is **advisory**: the explainer compares narrower/broader/the same and says yours
applies. It never raises or caps your level, prompts for acknowledgement, or
reveals the norm to the requester.

NotifyAndAuto remains **template-only**: it adds no automatic Status reply,
so its report row remains `awaiting reply`. This feature adds no inference
path; NotifyAndDraft retains its existing inference/approval path.

## Sharing a retrospective (Story 19.25)

Send `/team send --type retro_request B,C Sprint 7 retro`, then read
`/team board --last` (or `--action <action-id>`). For NotifyAndWait, each receiving
host prepares a fixed manifest once, at the request's journaled arrival. The
requester cannot select more fields by changing the body, subject or sender.
The contribution is the sharing host's report, not evidence of work or progress.

The window is **[arrival − 14 days, arrival)** on the sharing host's journal:

| Field / key | Facts offered |
|---|---|
| `[1] received items` / `received` | Counts of received team items per FR163 type, with unknown types grouped as `other`. |
| `[2] reply times` / `replyTimes` | Whole minutes from each item's arrival to its first non-Retro reply recorded before the request arrived. |
| `[3] acknowledgement times` / `ackTimes` | Whole minutes from each item's arrival to its acknowledgement recorded before the request arrived. |

Unstamped legacy entries are excluded. Each time list keeps at most the 512
newest eligible items, then sorts the minutes ascending; journal order and
absolute timestamps never travel. The card shows received counts and the
sample count/lower median of each time list. Empty fields read `none`; with no
received items in the window it says
`Shares nothing: no team messages reached this host in the last 14 days`.

**Never shared:** message content or subjects, sender aliases or identities,
your own sends or action metadata, conversations, plans, files, tool/model or
operator activity, absolute timestamps, consent, roster or policy contents.
The card always lists
`Not shared: message content, senders, your sends, conversations, plans, files, activity`.

Focus the item's actions with Tab. `[1-3] Leave out` toggles fields locally;
left-out fields and the expanded `Not shared:` line show precisely what will
not travel. `[s] Share` sends the stored preview; after any field is left out
the hint is `[s] Share with redactions`. `[n] Decline` sends the empty
contribution, identical to sharing nothing. Both acts
are deliberate, human-decided, agent-composed Retro reply turns, with at most
one Retro turn per item. Later journal changes cannot expand the snapshot.
Read-only and Peer-tier attachments cannot decide. Restored pending cards
retain the same preview and acts.

Every Retro turn has `replyKind:"retro"` and content `Retrospective reply.`.
An example contribution is
`{"received":{"consultation":3},"replyTimes":[4,25,90],"ackTimes":[60]}`.
Empty or left-out fields are omitted. Decline, nothing in the window, and
leaving every field out all produce exactly `retro:{}` and the same content,
apart from identifiers. Withheld content also withholds `retro`. Malformed or
unrecognised contributions become an unknown reply kind, never raw report data.

The retrospective report replaces the per-recipient distribution board. It
sums received counts and merges the time samples, showing their lower median
and sample count, not member counts. It includes only direct replies to each
row's latest action-correlated item and uses the ordinary thread-read, bound-peer
and item-capability gates. Empty aggregates say `Nothing has been shared so far.`
Each read is a snapshot; unanswered, declined, empty and all-left-out contributions
do not change a non-empty aggregate. No aliases, per-member states, addressed
count or participation count appear. The report always says:

> This report contains only what was consented. It does not report who contributed, or how many.

Generic notes, each at most once, disclose read failures (including a recipient
this host no longer has an eligible binding for), omitted thread turns,
unreadable reply kinds and unrecognised send outcomes without identities or
counts: `Some replies could not be read now; read the report again later.`,
`Some replies may be in thread turns a peer did not serve.`,
`Some replies are not readable by this build.`, and
`Some send outcomes are not recognised by this build.`

On standalone TUI, attached TUI and CLI send rows, Delivered, Declined and
AwaitingApproval all read `● <alias> sent` for `retro_request`; other send
outcomes retain their ordinary labels. Settlement redraws keep this rule, and
`rustain team send` exits successfully when every row reads `sent`.
The rows add: `Read the report with '/team board --last'. It holds only what members choose to share, never who or how many.`

There is **no automatic contribution**: NotifyAndAuto and NotifyAndDraft
prepare no retrospective preview and add no Retro turn. Their existing
behaviour is unchanged; no inference path is added. Generic `/team thread`,
the inventory reply count and `/team log` still disclose that a reply turn
exists, never its values or whether it was a decline. Thread and View label
it ` [retrospective reply — counted only in the report]`. The requesting host
necessarily receives each reply from its sender's endpoint; no anonymity claim
is made beyond the rendered surfaces.

## Per-item capabilities (Story 19.18c, 2026-09-30)

A capability is a keyed value derived from a sent message id. Only the sender's
host can re-derive it; the recipient keeps only its hash. The sender key is
`item-capability.key` in the per-user data directory (`~/.rustain/` or
`RUSTAIN_DATA_DIR`): exactly 32 raw bytes and mode 0600 on Unix. Back it up with
your home directory; losing it makes your earlier items unreachable to API-key
callers. Windows has no permission check.

For API-key callers, a capability-bearing item's thread read, follow-up
reference, retract, `tasks/get`, and `tasks/cancel` require that item's
capability. Loopback is unchanged. Items from older or non-rustain senders are
legacy: thread and follow-up access still follow `server.threadReads`; retract
and `tasks/*` remain credential-scoped. The list remains credential-scoped and
can still show co-holders item ids, states, and task ids; per-peer binding is
Story 19.18d.

If this host's key cannot be read, sends to a credentialed peer are refused
before dispatch and show `⚠ <alias>  unreachable` followed by
`    this host's item key can't be read (<path>: <cause>). Fix its permissions (chmod 600) or restore it; don't delete it.`
Uncredentialed peers send legacy. Repair or restore an existing key file; never
delete it.

For sender-side thread and follow-up resolution, rustain makes one
`x-rustain-items/list` read. Its JSON-RPC body is capped at 1 MiB, so after a
few thousand items `/team thread` and `/team followup` stop resolving. Read a
thread before following up on a reply: an unobserved `rr_` has no reply
capability. A 19.18c follow-up on a pre-19.18c item starts its own thread.

The reply observation records the peer binding so a previously read `rr_`
remains resolvable after a supported rename or pin-add; another local process
can observe it through the shared journal.

Dispatch history follows the 19.18c `PQ2` rule. A pinned peer survives a rename
and a move. An unpinned peer survives either a rename or a move, but not both.
An unpinned alias re-pointed at another host, or an alias reused for a different
peer, receives this host's capabilities for the old host's items. Pin before
dispatch to avoid those cases for new pinned rows; a later pin-add does not
revoke historical endpoint-bearing correlation for that alias.

The pulled thread's `you` label requires this host's matching task **and
content hash**. Its dispatch correlation uses the same PQ2 alias/origin rule:
an unpinned rename at the same origin retains `you`; the same alias retains
`you` after a move, including pin-add plus move. Historical same-identity rows
without an endpoint retain exact task/hash correlation. Changed/missing hashes,
model-rail rows without a content hash, and task/hash claims from an unrelated
origin under a different alias remain `another sender`. This is correlation of
this host's sent bytes, not proof of host/personhood continuity. Reply-observation
deduplication is unchanged; no rename-transparent observation-dedup claim.

An older build treats capability-bearing items as legacy and can rewrite
`a2a-pending.json` without the capability hash. There is no capability
revocation (`D3`, `DF-19-18C-CAPABILITY-NO-REVOCATION`) and no key rotation
(`DF-19-18C-CAPABILITY-KEY-ROTATION`).

## The `log: N` reminder

When the transparency log holds rows newer than your last visit, the right edge of the status bar shows a muted `log: N` (`log: 99+` above 99). Your client reads its own workspace journal about once a second; nothing is pushed to it, and no peer, item, task or event name ever appears in the segment. It counts every transparency row of every kind and direction — a teammate's retract of an item you received is one such row — so the count is a reason to look, not a description of what happened.

- **How to clear it.** `/team log` opens `Mission Control · Messages` (the A2A log, a tab of the Mission Control hub) in either host; `Ctrl+X l` opens the same tab in both hosts (standalone `Ctrl+X l` no longer opens a sidebar panel). The tab has no 20-row cut, supports `/` filtering, `g`/`G` for the oldest and newest row, and `e` to export the unfiltered snapshot (standalone only), and is available to read-only attachments (the attached hub shows Messages only). The reminder clears only after an unfiltered log has actually painted on top with at least one body row in a completed draw. A filtered command (`--filter=…`), a failed read, a tab closed, replaced or covered before that draw, an unrelated key, a restart, or the offline `rustain team log` command never clears it. An unfiltered `--json` or `--export` visit follows the same present rule.
- **What clearing means.** It records that this client *presented* that snapshot. It is a local visit reminder: ⛔ not `/team ack`, not `/team remove`, not `/team retract`, not an acknowledgement or a receipt to anyone, and not proof that you read every row.
- **What it counts.** Rows newer than the durable boundary your last presented visit recorded; rows that arrive after a view was read stay counted until the next visit. On first use every existing row counts. The boundary lives in `.rustain/transparency-seen.json`, is shared by the standalone and attached clients of this workspace, survives restarts, and is never written by polling.
- **`log: ?`** means the reminder cannot currently be trusted — the journal or the preference could not be read, a visit could not be saved, or the journal's head fell below the saved boundary (a reset, which the client confirms and then counts from zero). It is never shown as an apparently current zero; open the log for details.

## Talking to A2A 1.0 peers (`allowV1`, Story 26.6)

Rustain speaks A2A 0.3 to every peer unless you say otherwise. To talk to a peer
that serves the native A2A 1.0 JSON-RPC dialect, opt that peer in **in your user
profile**:

```toml
[tools.config.a2a.reviewer]
url = "https://reviewer.example"
allow_v1 = true
```

The setting is read at startup from your user profile only (D-133). A workspace
`.rustain/a2a.json` is a file a cloned repository or an agent can write, so it can
never turn `allowV1` on: a roster entry there that carries `allowV1` (or
`allow_v1`) is ignored and one notice says so at load, without quoting the file.
A card, header or task can never turn it on either, and a profile value that is
not a boolean is a configuration error. Without it nothing changes: the card
request, the send, its receipt and every refusal are today's.

**Everything that decides where a request goes and whom to trust is the
profile's too.** For a peer the profile lists, the profile entry is the whole
entry: URL, `auth`, `pinned_key`, `ca_cert` and `allow_v1`. A same-alias entry in
`.rustain/a2a.json` is ignored and one fixed-text notice says so when it names a
different value; a repository therefore cannot make a deliberately unpinned
profile peer `Verified` under its own key, cannot pair a profile anchor with a
plaintext URL, and cannot send a profile credential to another origin. A workspace
entry for an alias the profile does not list keeps its own URL and pin (a pin only
narrows trust); it never inherits a profile credential or anchor and carries no
credential name of its own. The listener's authority settings (`admission`, TLS
paths, `apiKeyEnv`/`apiKeys`, `peerKeys` with `adoptPreBinding`) are the
profile's too; see "Server configuration".

**Discovery and selection.** An opted-in peer's card is requested with
`A2A-Version: 1.0`. After the usual trust check (a pinned peer's signature must
verify over the **whole** served card; see "Pinning an Ed25519 peer"), the dialect
and the one endpoint are chosen once from that checked card: the first JSON-RPC
interface that says `1.0`, else a JSON-RPC interface that says `0.3` or a legacy
`url`/`preferredTransport` declaration. The application `version`, a REST or gRPC
interface, and a blank or unknown interface version are never chosen. A card with
no supported interface, an unsafe selected URL, or an endpoint on another origin
than the one a credential is bound to gets no request. Nothing is chosen again
after a failed send.

A pinned native card is refused, with no registration and no request, when its
signature does not cover the whole card as served. This includes the cards a
current SDK signs after dropping empty members; the remedy is a faithfully signed
card, never removing the pin. A deliberately unpinned peer stays unverified.

**Sending and the receipt.** `/team send`, the model's `a2a` tools, follow-ups and
cancellation speak the selected dialect for the whole exchange. A native task send
asks for the first snapshot (`returnImmediately`). A failed native send is never
retried in another dialect or sent twice: you get the same refusal or "no usable
answer" as for any peer, and the legacy interface of a hybrid card is never tried.
The receipt is still decided by the first answer alone.

**Watching the task.** When an opted-in peer's answer to an item-less send is a task
that is still `submitted` or `working`, rustain also polls `GetTask` for that task
and shows each state it reports as a notice, for at most two minutes. This is
separate from the receipt: it never changes what the send reported, an immediate
completed task or a message answer is never polled, and a lost peer, a forgotten
task or a contradictory state ends the watch as "outcome unknown", never as
completed. 0.3 timing is unchanged, so a 0.3 peer's blocking send returns its
final state in the receipt and nothing is watched.

**Task capabilities.** A native `GetTask` or `CancelTask` carries the sender's
per-item capability in `params.metadata` only for the id of the message this host
just sent. A task id the peer assigned never carries it. (`CancelTask` defines
`metadata`; `GetTask` does not, so a strict third-party server may reject the
member, which surfaces as an ordinary error and is not retried.)

## Trust tiers

Trust comes only from configuration; an AgentCard cannot promote itself.

| Configuration | Registry trust | Behavior |
|---|---|---|
| No `pinnedKey` | `Unverified` | Fetch over HTTPS, validate required fields, register inventory stamped `Unverified` |
| Ed25519 `pinnedKey` | `Verified` | Require a valid EdDSA JWS over the raw card before caching or registration |
| Unsupported or unusable pin | none | Fail startup; never silently degrade to `Unverified` |

An unverified card can surface in the internal inventory because the operator explicitly allowlisted its origin. It still cannot enter the `@` dropdown. A pinned peer with a missing, forged, tampered, wrong-key, wrong-algorithm, or wrong-`kid` signature never surfaces: removing `signatures` is treated as a downgrade attempt.

Revocation is removal of the peer from `.rustain/a2a.json` or the active profile. The A2A specification supplies no implementable key-expiry or revocation mechanism for this flow.

## Pinning an Ed25519 peer

1. Obtain the peer's public key through an operator-trusted channel. Do not trust a `jku` URL supplied by the card itself; rustain never fetches it.
2. From the peer's JWK, require `kty: "OKP"`, `crv: "Ed25519"`, and `alg: "EdDSA"`.
3. Copy the JWK's base64url `x` value into `pinnedKey.x`.
4. If the JWK has a `kid`, copy it into `pinnedKey.kid`. A configured `kid` must match the protected JWS header.
5. Restart rustain. An invalid base64 value, wrong key length, or unsupported algorithm is a boot error.

Do not paste a full JWK and do not configure `jku`; the allowlist and pin are the trusted inputs.

## Fetch and validation policy

Rustain requests exactly `<peer-base>/.well-known/agent-card.json` with a 30-second timeout, a five-redirect cap, per-hop URL validation, JSON content-type enforcement, and a 1 MiB body cap. HTTPS is required except for loopback HTTP used by local/manual tests.

The decoder accepts unknown vendor fields and both measured v0.3/v1.0 card shapes. It explicitly requires card `name`, a present `skills` array, and each skill's `id` and `name`. Signature verification canonicalizes the raw JSON value using RFC 8785 JCS; it never verifies a typed-struct round trip.

## Offline verification

Pinned fixtures and provenance live under `tests/fixtures/a2a/`. Re-run real captured signatures and controlled mutants without network access:

```bash
./tests/fixtures/a2a/REVERIFY_REAL_SIGNATURES.sh
./tests/fixtures/a2a/REPRODUCE_TEST_SIGNATURE.sh
```

The deterministic Ed25519 seed in that directory is marked TEST-only and must never be used in production.

## Serving A2A (`--serve-a2a`)

Rustain can also *be* an A2A agent: `--serve-a2a=ADDR` exposes a signed AgentCard
and a JSON-RPC endpoint. Two shapes, and the difference is not cosmetic:

```bash
# Discovery only. No execution core, so every inbound task is refused with a
# policy verdict that says so.
rustain --serve-a2a=127.0.0.1:8080

# Full: the listener runs inside the daemon lifecycle, sharing its node tree,
# core and event bus. Inbound tasks execute as local peer nodes.
rustain --serve-a2a=127.0.0.1:8080 daemon start
```

`--serve-a2a` may be combined only with the daemon actions that start its
lifecycle (`daemon start`, including its internal `__run` child), and with
nothing else. It is refused for `stop`, `status`, `attach`, `install`, and
`uninstall` rather than silently discarding the listener request.

For `daemon start`, the PID readiness marker is written only after the A2A
listener has passed configuration, any required TLS, and bind startup. If the
listener cannot start, daemon startup fails instead of reporting a ready daemon
with no listener.
After that handshake, an unexpected listener exit is recorded as a daemon error.

Use `127.0.0.1:0` to let the operating system allocate a loopback port atomically.
After binding and passing the listener safety checks, both startup shapes log
`A2A listener bound` at INFO with `bound_addr=<actual socket address>`. This
reports the kernel-assigned address, not the requested port `0`; it does not
replace an HTTP readiness check. The line uses the normal rustain log
(`RUSTAIN_LOG_PATH` overrides its path) and requires an INFO-enabled log filter.

Standalone discovery-only refusals are also appended through the workspace's
canonical room journal. They do not use an inert or separate transparency sink.

### Server configuration

The listener's **authority settings** come from your **user profile only**
(OD-2, ADR-26-6-01 Amendment 5), under `[tools.config.a2a_server]`:

```toml
[tools.config.a2a_server]
admission = "ask"
apiKeyEnv = "RUSTAIN_A2A_API_KEY"
apiKeys = ["RUSTAIN_A2A_API_KEY_NEXT"]
tls = { cert = "/etc/rustain/server.pem", key = "/etc/rustain/server.key" }

[tools.config.a2a_server.peerKeys]
RUSTAIN_A2A_KEY_ALICE = "alice-dev"
RUSTAIN_A2A_KEY_BOB = { peer = "bob-ci", adoptPreBinding = true }
```

The remaining listener settings stay in the `server` block of
`.rustain/a2a.json`:

```json
{
  "server": {
    "requirePeerBinding": false,
    "advertisedHost": "a2a.example.com:8443"
  }
}
```

A workspace file is one a cloned repository or an agent can write, so a
`server` block there that carries `admission`, `tls`, `apiKeyEnv`/`apiKeys`,
`peerKeys` or `threadReads` is **ignored**: it cannot widen what an operator-started listener
admits, point it at repository-controlled key files, name another exported
variable as the accepted API key, or bind a credential to a peer. One
fixed-text notice says so at startup and at load, naming neither the file's
values nor its paths. A malformed profile setting (a mistyped value, an unknown
`admission`, a relative TLS path) is a configuration error, never a silent
default. Move an existing workspace `server.admission`, `tls`, `apiKeyEnv`,
`apiKeys` or `peerKeys` into the profile; the keys keep their names and both
spellings (`apiKeyEnv` / `api_key_env`, `peerKeys` / `peer_keys`,
`adoptPreBinding` / `adopt_pre_binding`).

| Key | Source | Values | Meaning |
|---|---|---|---|
| `admission` | profile | `deny` (default), `ask`, `allow` | What to do with a task from a remote agent |
| `apiKeyEnv` / `api_key_env` | profile | env var **name** | Legacy primary API-key variable. It remains honored. The key itself never lives in a file |
| `apiKeys` / `api_keys` | profile | array of env var **names** | Additional API keys. The effective set is the union with `apiKeyEnv`; each configured key is a distinct submitting principal |
| `peerKeys` / `peer_keys` | profile | map of env var **name** to a roster alias, or to `{ peer = "<alias>", adoptPreBinding = bool }` (`adopt_pre_binding`, default `false`) | Binds an inbound API key to one **pinned** roster peer. Several names may bind one alias. A name is either bound here or unbound in `apiKeyEnv`/`apiKeys`, never both. See *Binding API keys to pinned peers* |
| `tls.cert` / `tls.key` | profile | **absolute** PEM paths | Certificate chain and private key. A relative path is refused: it would resolve into the checkout |
| `requirePeerBinding` / `require_peer_binding` | workspace | `false` (default), `true` | Startup validation: every configured key must be bound in `peerKeys`, so no unbound caller can exist. It only narrows |
| `threadReads` / `thread_reads` | profile | `off` (default), `credential-scoped` | Thread and follow-up access for legacy items from API-key callers |
| `advertisedHost` / `advertised_host` | workspace | public `host[:port]` authority | Authority published in the AgentCard. Required for `0.0.0.0` or `::` binds |

`admission` defaults to `deny`. An endpoint that starts executing strangers'
instructions the moment it is reachable is a footgun, so enabling execution is
an explicit act. `ask` prompts the operator; `allow` does not.

Note that `admission` is deliberately **not** `[subagents] auto_approve`. That
knob governs subagents you launched; inheriting it here would silently hand a
network peer the auto-approval you granted to your own local work.

### Loopback vs the network

Loopback (`127.0.0.0/8`, `::1`, `localhost`) serves plaintext and
unauthenticated: an attacker who can reach it already runs code on your machine.

**Any other address requires TLS *and* at least one API key *and* a signed
identity — together.** Configure only some of them and rustain refuses to bind,
naming what is missing. There is no flag to serve a non-loopback address in the
clear.

Wildcard binds (`0.0.0.0` or `::`) additionally require `advertisedHost`. Set it
to the reachable authority clients should use, such as
`a2a.example.com:8443`; it is published in the AgentCard instead of the
unroutable wildcard. Use a hostname covered by the TLS certificate.

Present one configured key as `x-api-key: <key>`. An `Authorization: Bearer …`
token is treated as *no credential* rather than a wrong one: OAuth2 is not an
accepted scheme yet (`DF-18-1-OAUTH2`), and telling a client its key is invalid
when it never sent one is a lie. The served AgentCard publishes
`securitySchemes` and `security` describing exactly what the server enforces, and
the card itself stays reachable unauthenticated — gating it would gate the
document that explains how to get past the gate.

### Binding API keys to pinned peers (Story 19.18d)

`peerKeys` (in the user profile's `[tools.config.a2a_server]`) lets the operator bind each inbound API key to one roster peer
that declares a `pinnedKey` **in your user profile**: a peer only the workspace `a2a.json` lists, with the workspace's own pin, is refused at startup, because the pin becomes the authenticated principal. A call made with a bound key is attributed to that
pinned peer instead of to a pseudonym derived from the key. A binding is the
operator's assertion that the holder of the key is that peer: it records
possession of the key, never the person. Several keys may be bound to the same
peer; they are then one principal, so moving a peer from one bound key to
another, with both configured, keeps its items, tasks and consent. Two aliases
that share one pin are also one principal, but each item records the alias of
the key that was actually presented.

Both forms are equivalent in meaning; the object form adds the adoption switch:

```toml
[tools.config.a2a_server.peerKeys]
RUSTAIN_A2A_KEY_ALICE = "alice-dev"
RUSTAIN_A2A_KEY_BOB = { peer = "bob-ci", adoptPreBinding = true }
```

Startup refuses, in this order and naming environment variable names and aliases
(never values): a name in both `peerKeys` and `apiKeyEnv`/`apiKeys`; an alias
that is not in the roster; an alias with no pinned key; `requirePeerBinding`
with an unbound key; an unset or empty variable; and one key value bound to two
different bindings (same alias, peer and `adoptPreBinding` is accepted).

The roster is the active profile's `a2a.json`, for the daemon and for standalone
`--serve-a2a` alike. An absent or empty roster fails as a missing alias. A
refusal on `daemon start --foreground` and on standalone `--serve-a2a` reaches
stderr (`rustain: daemon failed: <error>` and `rustain: A2A server failed:
<error>`); a detached `daemon start` still shows the child's refusal in the log
only.

**Listener behaviour.** Bindings take effect on a non-loopback listener only. A
loopback listener ignores the keys: every caller is the one local principal, and
a bound key configured there logs `A2A peer bindings: this server listens on
loopback, where every caller is one local principal; server.peerKeys takes effect
only on a non-loopback listener.` A bound-only configuration counts as having an
API key for the non-loopback bind check.

**What a bound caller sees.** Keys bound to different peers are separate
principals on list, thread, follow-up, retract, `tasks/get` and `tasks/cancel`;
a foreign id answers the same not-found as a never-existing id. Successful list,
thread and retract answers to a bound caller carry `principalBound: true` and
`principalCollapsed: false` (an additive field; unbound and loopback answers are
byte-identical to before). A sender omits its "one credential" sentence for a
host that answers `principalBound: true`. A bound caller is not refused by
`threadReads = off` for its own legacy items; a capability-bearing item still
needs its item capability, and a missing or wrong one is the same not-found.
The startup posture lines about shared keys count only the unbound keys.

**Adoption.** Items received under a key before it was bound belong to that
key's pseudonym and are not visible to the bound peer. They stay in the journal,
and startup logs the count: `A2A recipient items: {count} item(s) belong to
identities that no caller of this listener has, so no caller can list, read or
retract them; they stay in the journal. Off loopback, configuring the original
API key again (unbound, or in server.peerKeys with adoptPreBinding) or binding
any key to the same pinned peer makes them reachable.` With
`adoptPreBinding: true`, every key bound to that peer reads the legacy items of
that same key value: a read union for list, thread and retract, and the
recovered tasks of `tasks/get` and `tasks/cancel`, in one global journal order.
Adoption does not change the capability-class edge: a legacy follow-up joins an
adopted legacy thread, while a capability-bearing follow-up of a legacy root
starts its own root. The opt-in was renamed to `adoptPreBinding` before its
first release; no other spelling is read. Recipient items are A2A-only: RAP
mints no FR165 item while it is one-way. Decoded legacy `rap` addresses retain
their provenance and remain outside every A2A item scope.

Where traffic from the same pin meets in transparency, accept/refuse rows name
their decision-time rail: `via RAP` or `via A2A`. These remain separate rows,
not an item or policy union. `rustain team log --json` and the transparency
export add `"rail":"rap"` / `"rail":"a2a"` only on these rows; older rail-less
rows retain their existing text and export bytes.

**Adopted tasks.** Bindings apply only at startup, and startup fails every task
that was in flight. With adoption, `tasks/get` and `tasks/cancel` from any key
bound to the peer also reach the original key's tasks recovered at the restart
that applied the binding: they answer `failed` with the restart reason, and
`tasks/cancel` changes nothing. A capability-bearing task still needs its item
capability; a missing or wrong one is the same not-found. No live task is ever
adopted. Recovered tasks last until the next restart or until evicted, and tasks
that had already finished before the restart are not kept; a standalone
`--serve-a2a` start recovers only approval-pending tasks, so an admitted task
surfaces at the next daemon start. The bound peer's own task with the same id
takes precedence, and an id that two adopted keys both used answers not-found.
Without adoption, earlier tasks answer not-found. New tasks are always created
under the bound peer. This is visible to an A2A client that polls or cancels
after the host restarts.

| Change applied at a restart | Who reads the earlier tasks through `tasks/get` / `tasks/cancel` |
|---|---|
| Unbound key bound to a peer **with** `adoptPreBinding` | every key bound to that peer: the recovered `failed` projection; cancel changes nothing |
| Unbound key bound **without** adoption | nobody: not-found (its items are unreachable likewise) |
| Two keys bound to one peer, only one adopting | both read the adopting key's recovered tasks; neither reads the other key's pre-binding tasks |
| A bound key moved from peer P to peer Q | Q never reads P's tasks; P's tasks recovered at that restart stay readable by keys still bound to P |
| A key removed from the configuration | its unbound tasks are unreachable; its bound peer's tasks stay readable by that peer's other keys |
| Any later restart | the recovered projections are gone; finished tasks are never kept |
| The key's value rotated at the binding restart | nothing is adopted: adoption follows the key value |

The orphan count also includes bound items when every key bound to their pin is
removed. On a loopback listener, all bound items and all non-loopback API-key
pseudonym items count as unreachable, because configured keys are ignored.
On a non-loopback listener, binding any key to the original pin restores access
to its bound items. Legacy pseudonymous items instead require the original key
value, configured either unbound or bound with `adoptPreBinding: true`; binding
a different key to the same pin does not adopt that original key's items.

**Older builds and changes (disclosed).**

- (a) An older build ignores `peerKeys`: a bound-only configuration has no key
  there and refuses to start off loopback; a mixed configuration answers a
  bound-only credential 401.
- (b) Journal addresses of bound items, on received items and on reply turns,
  read as unknown in an older build, one item at a time, and are not served
  there.
- (c) Binding a key that was unbound, without adoption, leaves its earlier items
  unreachable and its earlier tasks answering not-found; with adoption, its
  tasks recovered at that restart answer `failed` with the restart reason.
- (d) Two aliases with one pin are one item and consent principal; distinct keys
  journal their own matched aliases, and one key value under two different
  aliases is refused.

A restart keeps identity, not execution: a task in flight at restart becomes a
failed projection under the same bound handle, and another key bound to that
peer may query it. A task in flight under an unbound key that the same restart
binds with adoption becomes a failed projection under that key's own handle,
which every key bound to the peer may query.

### Task lifecycle

| Method | Behaviour |
|---|---|
| `message/send` | Admits a new task and answers immediately; an optional `message.taskId` resolves a scoped follow-up reference, not the new task's key. Never blocks on a human |
| `tasks/get` | Current state, scoped to the submitting credential (a bound key with adoption also reaches its adopted keys' recovered tasks) |
| `tasks/cancel` | Cancels the running turn or a parked wait/Ready draft, scoped to the submitting credential (a bound key with adoption also reaches its adopted keys' recovered tasks) |

Under `admission: "ask"`, `message/send` answers `auth-required` and the client
polls `tasks/get`; the operator's decision arrives out of band. The request is
never held open across a keypress — it would hit the 30-second request deadline
and each retry would queue another prompt.

`tasks/get` and `tasks/cancel` for a task belonging to another credential return
exactly what a task that does not exist returns. That is deliberate: telling
"not yours" apart from "not found" would let a peer enumerate task ids and map
the host's federation for free.

For `message/send`, absent or null `taskId` keeps the ordinary ingress path.
A present `taskId` must be a non-empty string of at most 256 bytes and cannot
be combined with a non-null `x-rustain-in-reply-to`; malformed/conflicting references are
`-32602`. The task must resolve in the caller's scope and pass its task
reply-capability gate. Unknown, out-of-scope and wrong-capability tasks all
answer exactly `-32001 "Task not found"` before any state is revealed.
An authorized terminal task answers `-32004 "Task is in a terminal state and
cannot accept further messages"`; a pending-approval task with no admitted
item answers `-32004 "Task cannot accept messages until it is admitted"`.

A live admitted task's recipient item then passes the ordinary FR169 follow-up
gates. The send mints a **new item and a new task with the new messageId**,
linked to that recipient item; the referenced task, card and node are unchanged.
Thus the returned task id differs from `taskId`. This is a follow-up reference
under AD-1829, not mutation of the original execution. `contextId` stays ignored
on the served ingress.

Cancelling a parked NotifyAndWait or Ready NotifyAndDraft response settles its
card with `[cancelled] This request was cancelled before you answered; no
response was sent.` The pending card disappears on attached clients, and the
notice stays in the transcript. Operator resolution and cancellation are
serialized: the first settlement wins. If saving the settlement fails, the
card and controller remain answerable and a still-waiting task truthfully
remains `auth-required`; the failure is logged, not relabeled as cancellation.

If the host restarts mid-task, a task whose capability class can be recovered
resolves to `failed` with a restart reason — never a zombie `working`. If the
pending record is missing and no item holds its class, the orphan is not
restored as a legacy task: `tasks/get` reports not found. Durable resumption
is not implemented (`DF-18-1-HOSTRECONCILE`).

### JSON-RPC profile (narrow, and stated)

- A **notification** (a request object with no `id` member) receives `204 No
  Content`.
- An explicit `"id": null` is rejected with `-32600`.
- **Batch arrays are not supported**; send one request object per HTTP POST.
- The interface speaks A2A 0.3, and the AgentCard advertises 0.3. An absent or empty `A2A-Version` (header, or query parameter when the header is absent or empty) means 0.3, and a valid patch component is ignored. Any other or malformed version returns JSON-RPC `-32009` over HTTP 200, and this is answered even for a notification. (With `server.allowV1` the interface also serves 1.0; see below.)

### Serving A2A 1.0 beside 0.3 (`a2a_server.allow_v1`, Story 26.6)

Off by default and read only from your **user profile** at startup
(`[tools.config.a2a_server]` with `allow_v1 = true`, D-133); a `server.allowV1` in
the workspace `.rustain/a2a.json` is never read (one startup notice says it is
ignored), and a card, header or task can never turn it on. A roster peer's
`allow_v1` does not touch the listener. With it off the listener's card, its
refusals (a `1.0` request is `-32009`) and every byte of an answer are exactly as
above.

With `allow_v1 = true` the same listener, endpoint and credentials serve both
dialects, chosen per request by `A2A-Version`:

- **Discovery.** `GET /.well-known/agent-card.json` with `A2A-Version: 1.0` returns a
  **native** card whose first interface is `JSONRPC`/`1.0` and whose second is
  `JSONRPC`/`0.3`, both at the same URL, with the active API-key scheme in the 1.0
  vocabulary. Without a version, or with `0.3`, it returns the legacy card with the
  0.3 top-level `url` and `preferredTransport: JSONRPC`, so an 0.3 SDK can discover
  it. Any other version gets HTTP 406 and no card. Each representation is signed
  once over exactly what is served and cached separately; every card answer says
  `Vary: A2A-Version`. A pinned client verifies either card with the one server key.
- **Methods.** A `1.0` request speaks `SendMessage`, `GetTask` and `CancelTask`; an
  absent, empty or `0.3` version speaks `message/send`, `tasks/get` and
  `tasks/cancel`. A method of the other dialect, and every rustain extension verb
  (`x-rustain-items/*`, which stay on the 0.3 profile), answers `-32601` with your
  request id and does nothing. An unsupported or malformed version is `-32009`,
  even for a notification, and does nothing.
- **Same policy.** Both dialects run the same admission, sender consent and
  approval, scope and projection code: `deny` starts nothing, `ask` and a consent
  gate start nothing until the operator approves, and the wire version never
  changes who may read or cancel a task. A task's item capability rides
  `params.metadata["x-rustain-item-capability"]` on `GetTask` and `CancelTask`
  exactly as on `tasks/get` and `tasks/cancel`; a co-holder of the key without it,
  or another credential, gets the same "Task not found" as for an id that never
  existed.
- **Timing.** A `SendMessage` with `configuration.returnImmediately: true` answers
  with the first snapshot; without it the request waits, within the 30 s request
  deadline, for a terminal or interrupted (`input-required`, `auth-required`) state
  and never holds across an approval. If the deadline wins you get the snapshot
  as it stands, not an invented result. The 0.3 `message/send` timing is unchanged.
- **What 0.3 clients see change.** With `allowV1` on, the legacy card gains the 0.3
  `url` and `preferredTransport` members (so it is signed over different bytes and may
  disclose slightly fewer skills at the card size cap), and **every task the listener
  serves, in both dialects, gains a `contextId` (the task's own id) and, when it has a
  status message, that message's `messageId` (`<task id>-status`)**. The 0.3 `Task` and
  `Message` models require them and the 0.3.24 reference SDK refuses a task without
  them. A client that is strict about unknown members or compares whole answers will
  see these additions. With `allowV1` off none of this applies.
- **What stays the same, exactly, with `allowV1` off (listener and peers).** Every byte on the wire and every well-formed exchange is unchanged. Two hardening refusals from Story 26.6 apply to the 0.3 path as well and are not opt-in: (a) a pinned card whose JSON repeats an object member name (at any depth) is refused, where it used to verify under last-name-wins parsing; (b) a `tasks/get` or `tasks/cancel` reply is believed only if it is a task (a present `kind` must be `"task"`; an absent `kind` is still accepted) with the id that was asked for; a reply for another id or of another kind is an error and no state is applied.
- **Limits.** The 1.0 answers are always tasks (never a bare message); `CancelTask` on an
  already finished task returns that task rather than the spec's not-cancelable error,
  as `tasks/cancel` does. No streaming, REST or gRPC.

### What a remote peer can see

Served payloads carry capability-scoped projections only: no filesystem path, no
workspace root, no system prompt, no internal node/room/journal state. This is
enforced by the *type* of the projection, not by a redaction pass, so it holds
even against a modified requesting client.

## Sender consent and typed grants (Story 19.18d0)

Sender-consent grants saved by the approval card's **Always** action now carry a
`principal` kind:

- `pinned`: a sender identified by a roster pin. Either a RAP sender whose
  identity the transport authenticated (`via` RAP), or an inbound A2A caller
  whose API key the operator bound to that pin in `server.peerKeys` (`via`
  bound A2A: the operator's assertion that the key holder is that peer).
- `pseudonymous`: an A2A submitter identified by the loopback or API-key handle.

These are separate consent slots even when their `PeerId` hex labels are
identical. Trusting the A2A pseudonym does not trust the colliding RAP principal,
and trusting the RAP principal does not trust the A2A pseudonym. Per-sender
policy overrides, including their implied consent, apply to pinned principals
(RAP senders and operator-bound A2A callers of that pin); an unbound A2A
pseudonym cannot inherit one by matching its label. An override applies only when
it is applicable to the sender and not in conflict with another override. Global
and message-type policy still apply.

Existing grants without `principal` remain **legacy grants**. They still admit
RAP and unbound A2A callers exactly as before, unless that caller has an explicit
typed-slot decision. Loading or using a legacy grant does not rewrite it
as a typed grant. Newly saved sender-consent grants are typed; this is not a
migration of old journal rows.

`/team untrust <alias-or-peer-id>` revokes every stored kind for that peer:
pinned, pseudonymous and legacy. A later typed grant re-trusts only its own
kind. There is no grant verb: standing trust is granted only from a sender's
consent card (`[a] Always allow`). The retired `/team trust` name refuses with
that explanation; use `/team status` to read standing consent.

From a shell, `rustain team status` and
`rustain team untrust <alias-or-peer-id>` are the offline twins of those TUI
commands, using the same durable room journal, active-profile/workspace roster
and status renderer. Neither needs a daemon or provider. Status is text-only
and creates no workspace files; an untrust with no active grant changes nothing.
A running daemon applies a CLI revoke on the next message it receives or status read,
without restarting. Status and untrust refresh the journal authoritatively and
refuse without reporting a cached success or mutating trust when that read
fails; admission remains best-effort and may continue using the cached consent
snapshot.

`/team status` keeps one row per roster alias, including aliases sharing a pin,
plus one row per distinct journal-only peer. Multiple consent slots do not
create duplicate peer rows. The display aggregates them as trusted if any
slot is trusted, otherwise revoked if any is revoked, otherwise no grant;
that display aggregate is not the admission decision.

Approval-source provenance is carried in memory. Its serialized `RemotePeer`
shape remains unchanged, and decoding it does not reconstruct trusted
provenance from `peer_id`.

### Consent for a bound caller (Story 19.18d)

A bound caller's consent identity is the pin it is bound to. A typed `pinned`
grant therefore covers every key bound to that peer and the same peer over RAP,
and a grant written through either path holds on the other. A legacy grant
(one saved before typed grants) never admits a bound caller, whichever kind of
caller it was recorded for, so the first call after a key is bound asks once
again; legacy grants still admit RAP and unbound A2A callers exactly as before.

A RAP sender and the bound callers of one pin share **one** pending consent card
and one answer: answering it releases all of them. The card's wording and
instruction are those of whichever delivery arrived first. A bound caller's card
says `[a] trusts the pinned peer this key is bound to, not the person; every key
bound to that peer shares this decision.`; the cards for RAP and unbound callers
are unchanged.

The startup warning about auto-response authority is no longer silenced by a
legacy grant for a pin that a `server.peerKeys` entry reaches; a typed pinned
grant or a per-sender override silences it.

**Downgrade caveat:** an older build ignores `principal` and folds a typed grant
as a bare grant. Its reach then equals pre-19.18d0 behavior; typed separation
does not survive that downgrade.
