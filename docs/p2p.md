# P2P peer transport

`rustain peer` is the operator surface over the QUIC peer transport: a
per-workspace allowlist of peers that may reach this host, plus a small set of
verbs for exchanging liveness and context with them. The same verbs exist as
`/peer …` in the TUI; both faces parse into the same decision cores and print
the same strings.

In the TUI a `/peer …` result appears below the conversation until the next
message or command is submitted; a newer result replaces it.

P2P is off by default for `cargo install`. **Published release assets up to and
including `v0.1.3` do not contain it; `v0.2.0` and later do** (Story 19.5); source
builds need `--features p2p`:

```bash
cargo build --features p2p
```

The verbs themselves compile in every build. In a build without the feature,
`peer ping` and `peer share` refuse with "this build was compiled without the
peer transport", while `peer invite`, `peer add`, `peer list`,
`peer show`, and `peer revoke` are transport-independent and work normally.

## Paired conversation

The conversation path is separate from `ping` and `share`. A confirmed current
pairing, a running peer-transport daemon and explicit conversation opt-in on
**both** hosts are required; a pin alone is not a pairing. See
[daemon configuration](daemon.md#paired-conversation-policy) for the
operator-owned policy and writer surfaces.

```sh
printf '%s' 'Please check the deployment' | rustain peer send server
printf '%s' 'Is it ready?' | rustain peer send server --ask agent --mode queue
printf '%s' 'Yes' | rustain peer send server --reply-to THREAD/MESSAGE
```

`peer send` reads one nonempty message of at most 32 KiB from standard input.
`--ask agent|operator` requests a reply; `--reply-to THREAD/MESSAGE` answers
an open ask from that peer and cannot be combined with `--ask` or `--thread`.
`--thread` continues a named thread for a non-reply. `--wait` sets the
observation deadline in seconds (default 60). The sender does not take the
writer lease, decide a held message, or automatically resend.

Delivery choices are `steer` (default: after the current step, in the next
request), `queue` (after the current turn), `hold` (wait for the receiving
writer), and `interrupt`. An interrupt stops the exact step that was running
when it arrived, only when the receiving host's own profile sets `can_interrupt`
for your peer (and does not refuse it); the receiver re-reads the pairing and
the message's validity just before it cancels, and its replacement waits until
the cancelled step is proved cleaned up (the process group of each command it ran; a program that moved to its own group, as under `timeout` or `setsid`, is not covered. A command that is stopped or times out takes down what it started, also outside a paired session). Without that permission the receiver
refuses it as not permitted and the running step finishes. Nothing in the
message or the sender can grant it, and an interrupt between local sessions
stays refused. The receiver can hold even other
modes: its policy, wake limits or cold start may require it. A pending consent decision can initially appear as
`unavailable`, not a typed pending result.

The body-free status lines distinguish `queued` or `held` in the receiver's
mailbox, `admitted` by the provider, and `answered` by a locally matched
reply; none means that work finished. `unknown` is not proof of failure:
the message may have arrived, so it is not resent automatically. Late
evidence is labelled separately. Empty or oversized input, an invalid reply
handle, an unavailable local send record, absent conversation opt-in, and an
unqualified pairing can refuse a send. The receiver can also refuse consent,
expired or revoked authority, a stale interrupt, a full mailbox, or an
invalid or already-consumed reply parent.

## What `peer` manages

Every verb in this family uses `.rustain/p2p.json` as the operator's transport
allowlist, together with the pairings `rustain pair` records beside it (see
[Two owners](#two-owners-the-roster-and-the-pairings)). `peer add` writes the
roster; `peer revoke` removes from both; the rest read. The roster file is
deliberately independent of
`.rustain/a2a.json`, the HTTP A2A allowlist: an A2A `allow` never opens the
transport, and an alias that exists only in the A2A config never resolves to
a transport target. The two rosters share no resolver.

Two sibling files complete the picture, kept separate so an older binary can
never misread one file's keys as another's:

| File | Role |
|---|---|
| `.rustain/p2p.json` | Transport allowlist: the pins **you** added with `peer add` (a pairing never writes it) |
| `.rustain/p2p-pairing.json` | Pairing journal: the pairings `rustain pair` completed, and the revoke fences (a versioned file; do not edit it) |
| `.rustain/p2p-migration.json` | Present only after an earlier build's pairings were moved here; do not edit it |
| `.rustain/p2p-reach.json` | Reach store: this host's own advertised address, and addresses imported from peers' tickets |
| `.rustain/relay.json` | Relay mode: `disabled` (default), n0's default relay, or a relay you configured |

Three invariants hold across every verb:

- **Tickets grant reach, not authority.** A ticket lets one host dial
  another; it confers no tool, action, or capability authority. `peer ping`
  and `peer share` mint no capability token and reference none.
- **Importing requires fingerprint confirmation.** `peer add` pins a key only
  after an explicit interactive confirm of the fingerprint it prints. There
  is no `--yes` and no `--force`.
- **Peer context is tainted.** What a peer sends — a ping answer, a shared
  summary — is attributed, never verified. A signature establishes who said
  it; it says nothing about whether it is true.

## Reach and relays

Every surface that displays peer configuration ends with the reach limit. On
an install with no `.rustain/relay.json` it reads exactly:

```
Reach limit: directly-addressable peers only; relay disabled.
```

That is the default mode, not a permanent property. Configuring a relay in
`.rustain/relay.json` — n0's default set or your own host — widens the same
sentence to name the relay that composes. A relay a *peer* names in its
ticket is a claim, recorded and shown as such; it is dialed only if you
configured that relay yourself.

Where a relay carries traffic, `peer list` and `peer invite` print a
disclosure: the relay host observes which endpoints exchanged traffic, when,
and how much. Running your own relay moves that observer from the vendor to
you; it does not remove it. A change to `.rustain/relay.json` takes effect
when the daemon restarts.

### Running your own relay: who it carries

`rustain relay serve` (a build with the `relay-server` feature) makes you
choose who may use its bandwidth. There is no default:

```bash
# Carry only endpoints you pinned in a directory you manage.
rustain relay serve --admission-workspace /srv/rustain/relay-admission ...
# Carry anyone who knows the relay's URL. It says so at start and in the unit.
rustain relay serve --open ...
```

A `relay serve` with **neither** option exits before binding anything and names
both, so an upgrade never opens or closes a relay without you picking one;
both together are refused too. Only the literal `--open` flag opens a relay:
no environment variable, config file or profile does.

**The admission workspace** is a separate directory you manage, outside any
agent's project. Inside it, use the ordinary commands:

```bash
cd /srv/rustain/relay-admission
rustain peer add hq rustain-peer1.…      # compare the fingerprint, then confirm
rustain peer revoke hq
```

The relay reads `.rustain/p2p.json` again at **every new connection**, so an
added pin works on that endpoint's next connection and a revoked one is refused
on its next connection, with no restart. A connection that is already open may
finish; this is not an eviction. The decision uses the endpoint key the client
proved it holds, never an alias, header or ticket, and an alias with no pin
grants nothing. A missing, empty, malformed, oversized, unreadable or unsafe
roster admits nobody, **including an endpoint admitted a moment earlier**, and
admission returns only when a valid pin is restored. Never run a peer daemon in
this directory and never use one of your hosts' own workspaces as it.

**Provisioning.** The path must be absolute and canonical (no symlink on it);
every directory on it and the roster must be owned by root or by the account
running the relay, writable by neither group nor others, and carry **no extended
POSIX ACL** (an ACL's entries are not visible in the mode bits, so a directory
or roster with one is treated as unsafe; this is checked on Linux, the only
platform where `--admission-workspace` is supported) and live on a **local
filesystem with known ownership semantics** (ext2/3/4, xfs, btrfs, tmpfs,
ramfs, overlayfs, f2fs, zfs, bcachefs). A network or FUSE mount (CIFS/SMB,
NFS, FUSE, 9p, anything unknown) is refused, because there the absence of an
ACL says nothing about who can write; run the relay's workspace on a local
disk instead. Otherwise the relay will not
start (and an unsafe roster admits nobody, reason `acl`, `fs` or `invalid`). The
roster must be a JSON document of objects: an entry or pinned key written as an
array closes admission. A root written into a generated unit may only use
letters, digits and `/ . _ - + : @ ,`; any other path (spaces, `$`, `\`,
quotes, `;`, `%`, non-ASCII) is refused when rendering rather than escaped.
`peer add` and `peer revoke`
write `.rustain/p2p.json` with mode `0600` the first time; a relay run by a
**different** account (a systemd `DynamicUser`, for example) needs to read it:
run the peer commands as root in a root-owned `0755` directory, `chmod 0644
.rustain/p2p.json` once, and later `peer add` / `peer revoke` keep those read
bits and the file's group (if the group cannot be kept, they stop and leave the
file unchanged rather than replace it). The service gets read and traverse
access, never write access, and nothing is copied at start.

**What the operator sees.** The ready block says `admit  pinned endpoints
only` and names the root. The first refusal in a quiet relay prints
immediately on stderr as `relay admission refused: <peer id> (<class>)`, with
a class of `not-pinned`, `empty`, `absent`, `invalid`, `unavailable`, `busy`,
`acl` or `fs`.
After that at most one such line and one `N more refused in the last second`
summary are printed per second, so a burst of strangers cannot flood the log;
the refused client is always refused. Lines never carry a ticket, header,
address, alias or any text from the roster.

**Upgrading an existing relay.** Your service started `relay serve` without a
choice; it now refuses to start. Either add `--admission-workspace <dir>` to
its `ExecStart` (provision the directory and pin your hosts first) or add
`--open` to keep the previous behaviour knowingly. `relay serve
--print-service-unit` renders a unit that requires and keeps the choice.

**What admission is not.** It decides who may use *this* relay. It is not a
pairing ceremony, not task or tool approval, and not a network firewall: a
stranger can still reach the relay and be refused at the handshake, and the
relay still sees which endpoints exchanged traffic.

**A ticket without an address grants no reach.** If no address is configured
for this host when you run `peer invite` (nothing in
`.rustain/p2p-reach.json`), the ticket carries your key and an expiry only.
The recipient can pin you, but cannot dial you: you still owe them a
reachable address by another route. The CLI says so on the ticket itself,
and it never reports the case as unreachability — it is a missing
configuration, not a network observation.

## The verbs

| Verb | Purpose | Requirements |
|---|---|---|
| `list` | Show the effective peers: your roster and the pairings, each labelled with its source | none; read-only |
| `show` | Print one entry's key and peer id whole, and its source | none; read-only |
| `invite` | Mint a ticket that lets one person reach this host | none; read-only, offline-safe |
| `add` | Import a ticket after a fingerprint confirm | interactive terminal |
| `revoke` | Remove a peer (its pin and its pairing) and journal it | none |
| `ping` | Send one signed frame and report the answer | pinned peer with an address on file |
| `share` | Advertise an artifact's signed handle into a Topic | pinned peer with an address, running daemon |

### `rustain peer list`

```bash
rustain peer list [--json]
```

Read-only **effective** list, headed `Transport peers` with the listener flag
(`on`/`off`) when it could be read: the pins in `.rustain/p2p.json` **and** the
pairings `rustain pair` recorded, each row labelled with its source (`pinned` is
your pin, `pinned by pairing` is a pairing's, `pinned (operator and pairing)`
means both name exactly that alias and key). A pairing shows here even though
`p2p.json` is unchanged. A row the two owners disagree about, or that an earlier
pairing's migration holds, reads `unresolved` and says why. Four input states render
distinctly: no allowlist at all ("this host admits no peer"), a present and
empty allowlist ("admits nobody" — a deliberate posture, not an error), an
unreadable list, and a populated one. The footer states the count,
that admission is checked per frame, the reach limit, and — on a
relay-composed host — the relay disclosure.

This list is **configuration, not connection status**: it binds no transport
and reports no last-seen, connection state, or tier. Absent facts render as
`—`, never as a zero.

`--json` emits schema version `1.1`: `schema_version`, `config_path`,
`state` (`absent` | `empty` | `unreadable` | `populated`), `reason` (only
when unreadable), `peers` (each with `alias`, `peer_id` — `null` when the
entry carries no pinned key — `pinned`, `source` — `operator`, `pairing` or
`operator+pairing` — and, when the peer cannot be used now, `unresolved`),
`reach`, `relay_disclosure` (only on a relay-composed host), and
`configuration_not_connection_status: true`.

### `rustain peer show <alias>`

Prints one entry's pinned key and peer id **in full**, and which owner names it.
The short head…tail form used in roster rows is a recognition aid, not a comparison
aid, so fingerprint comparisons happen here. An unknown alias prints the
same four-state copy as `peer list` plus the configured count.

## Two owners: the roster and the pairings

A peer can be authorised by two owners, each kept in its own file:

- **You** — the roster, `.rustain/p2p.json`. `peer add` writes it and nothing else
  does. A pin of yours is usable within its own scope and never carries a
  pairing's relay.
- **A pairing** — the journal, `.rustain/p2p-pairing.json`. `rustain pair`
  records the pairing there, bound to the exact route (and relay) it agreed. It
  never writes `p2p.json`: completing, cancelling or recovering a pairing leaves
  your roster exactly as it was.

The same alias and key in both is two independent owners: ending the pairing
leaves your pin, and a pin of yours alone never gains a pairing's relay
exception. `peer revoke` removes **both** (see below).

**A collision is refused.** A new pairing or `peer add` is refused when its alias
already names a different key, or its key already has another alias, in either
owner. If the two ever disagree (for example after a hand edit of `p2p.json`),
`peer list` shows both sources as `unresolved`, and exactly the peers they name
are refused until you resolve it with `rustain peer revoke`; unrelated peers are
unaffected.

### Upgrading from a build that pinned pairings on the roster

An earlier, unreleased build wrote a pairing's pin into `p2p.json` and tracked
who owned it in `.rustain/p2p-provenance.json`. This build moves such a
workspace on its first pairing command or daemon start, under the roster lock,
in a crash-safe order (it records the plan in `.rustain/p2p-migration.json`
first, and a restart finishes it):

- a pin the old record proves belongs to the pairing alone is removed from the
  roster, and the pairing stays authorised by the journal;
- a pin you also owned (one you added, or one that was on the roster before
  pairing existed) is kept, as yours;
- anything the old record cannot decide — missing or unreadable provenance, a
  route that is not the pairing's exact write, another pairing naming the same
  alias or key — is **held**: it grants nothing, `peer list` shows it as
  `unresolved`, and `rustain peer revoke <alias>` resolves it. Nothing is guessed
  and nothing is deleted. An earlier revoke of the old build that was still
  owed when the move started is settled by that build's rule where its record
  decides it; where the record is missing or unreadable, the pin it covered is
  held, never removed. The move removes a pin only while the roster is still
  exactly the one it planned from; if the roster changed in between, nothing is
  removed on the old plan.
- If the old journal was already deleted before the move started, nothing says
  a pin was a pairing's: it stays as a pin of yours. If it is deleted after the
  move started but before it finished, the workspace is refused (nothing is
  authorised from it) until the journal is restored. If it is deleted after the
  move finished, the journal's pairings are gone with it, and your roster is
  untouched.

A migration record from a newer build, or one that cannot be read, is refused,
and nothing is authorised from it.

### Do not use an older build in a paired workspace

Once a workspace has paired with this format, **older binaries are unsupported
there**: their `peer revoke` knows only `p2p.json` and cannot fence a pairing the
journal owns, so it can leave a pairing authorised after you believed it revoked.
That covers every older executable: the `peer` commands, the daemon and any
background process. This build recognises its own versioned files, refuses a
newer or incomplete format, and refuses a running daemon that is not compatible
(`rustain pair` checks before it mints anything). It **cannot** stop an older
executable that ignores the markers and edits `p2p.json`, and a hand edit that
bypasses the lock cannot be ordered against a concurrent revoke. Stop or exclude
older processes before pairing, before upgrading a paired workspace, and before
any revoke you rely on.

### `rustain peer invite`

```bash
rustain peer invite [--ttl <duration>] [--name <name>] [--qr]
```

Mints a ticket and prints it. The ticket is Ed25519-signed with this host's
local identity key and carries the host's public key, its claimed network
addresses (from `.rustain/p2p-reach.json`), an expiry, and optionally a
suggested name. Output includes the fingerprint — sha-256 of the key, hex,
head…tail — for the recipient to compare out of band.

The copyable blob is the artifact. The ticket is not a secret and not a
credential: holding it admits nobody, its reach is bounded by the expiry,
and both sides still pin each other's keys.

- `--ttl` — how long the ticket stays usable. `30m`, `12h`, `7d`, or a
  second count; must be positive; defaults to 24h.
- `--name` — a name to suggest to the recipient. Advisory only: they choose
  the alias their own config records.
- `--qr` — also render the ticket as a QR. Opt-in and size-gated: below the
  terminal size a complete code needs, the CLI names the requirement and
  prints the blob only — never a partial or scaled code.

Addresses in a ticket are **claimed**, nothing stronger: the self-signed
signature proves possession of the key, not ownership of the sockets.

### `rustain peer add <alias> <ticket> [--allow-local-addresses]`

The trust gate. `add` decodes the ticket, verifies its signature and expiry
(a malformed, expired, or altered ticket refuses with its own reason and
writes nothing), filters the claimed addresses, then shows a confirm card:
the fingerprint, the claimed addresses themselves, the expiry, and the
suggested name. Pinning happens only on an explicit `y`; anything else —
`n`, an empty line, EOF — declines and writes nothing.

- **No bypass exists.** There is no `--yes` and no `--force`. Without a
  terminal, `add` refuses with a named reason and writes nothing.
- **Key mismatch refuses.** A ticket offering a different key for an alias
  you already pinned prints an alarm with both fingerprints (head…tail, so
  both ends stay checkable) and binds no key. The only accept path is two
  separate verbs: `revoke` the alias, then `add` the new ticket.
- **Same key, new address = reach refresh.** Re-importing a ticket whose key
  matches the pin updates the address on file only; the card says the key is
  not up for decision and no new trust decision is recorded.
- **One identity, one alias.** Pinning an already-pinned key under a second
  alias refuses; revoke the first alias instead.
- **Addresses are filtered before anything is persisted.** A refused address
  refuses the whole import — the pin is never kept while the address is
  silently dropped. `--allow-local-addresses` accepts claimed addresses that
  point into this machine or local network (two hosts on one machine need
  it); it is not a confirm bypass.

An unreadable `.rustain/p2p.json` refuses the write so nothing hand-edited
is overwritten. After a successful pin, admission takes effect on the peer's
next frame, with no restart.

### `rustain peer ping <alias> [--count N] [--interval <duration>]`

Sends one signed frame to a pinned peer and reports its verdict. The
frame carries a fixed body, `ping` — no operator-supplied content — with a
unique nonce per frame and a 60-second validity window.

The outcome vocabulary is exact: **accepted** or **refused** only when this
host actually received and validated a verdict; an unanswered frame reports
**outcome unknown** and points at the peer's transport log. Never
"delivered", never "verified". A separate line reports how the frame that
produced the verdict travelled: carried directly, carried through a relay
(which therefore saw the exchange), or over a transport this build does not
name. Because iroh holepunches after connecting, a multi-frame run can
honestly migrate relay→direct mid-run.

RAP application messages are one-way. The receiver returns only an
accepted/refused verdict, never response text; its response-mode setting does
not run a reply. Conversational replies use A2A.
`team log`, `/team log` and the Mission Control · Messages tab label RAP accept/refuse rows
`via RAP`; accepted rows say `message delivered one way; no task runs and
nothing is sent back` (older rail-less rows are unchanged).

- `--count` — frames sent on one connection; default 1; `0` is refused at
  parse. More than one exists to watch a revocation take effect between
  frames on an open connection.
- `--interval` — wait between frames; `500ms`, `2s`, `1m`, or a bare
  millisecond count; zero means "as fast as the connection allows"; ignored
  when `--count` is 1.

Every refusal names what was **not** sent: unknown alias, no pinned key, no
address on file (import a ticket that carries one), the peer names a relay
you do not use — a posture, not a verdict about the peer — dial failure,
feature disabled, or a local fault.

### `rustain peer share <alias> <artifact> --topic <id> [--summary <text>]`

Advertises one room artifact's **signed handle** into a Topic. What crosses
is the artifact id, its content hash, its producer, and a ≤240-byte summary.
The artifact's contents stay on this host; this cut ships no body-fetch
protocol at all.

- `--topic` — required. A correlation id: teammates use the same string to
  share one thread of context.
- `--summary` — a ≤240-byte human summary. Empty or oversized is refused,
  never truncated: a shortened summary is a different claim than the one the
  signature covers. Without it, a derived line states what the artifact
  *is* — "record artifact produced by …" — never what it means.

Disclosure is an explicit operator act: nothing sweeps the memory store,
nothing shares on capture, and no turn publishes context as a side effect.
The verb is fire-and-forget — output says the handle was *advertised*;
nothing comes back to confirm the peer took it or read it.

`share` needs a running daemon (`rustain daemon run`), which owns the Topic
store and the bound transport. The daemon-side share act grants the
addressed peer **membership of this Topic** — that, and nothing beyond it.
The receiving agent reads the summary as tainted context: the signature
establishes attribution, never truth.

On the receiving host, each admitted frame carrying handles leaves one durable
`⇣ topic-received` row naming the sender, topic, artifact ids and topic-feed
sequence. Find it with `rustain team log --filter kind=topic-received`, `/team log`,
or the `Ctrl+X, L` panel, including after a restart. It records a handle arriving,
not an artifact body arriving or being read; the artifacts stay on the sender.
Heads-only re-advertisements write no receipt row (a divergent head still gets
its own row), and the handle's summary text is never logged.

Refusals name what was not shared: unknown alias, no pinned key, no address
on file, a relay-only address you have not configured, feature disabled, no
daemon, no such artifact in this workspace's room (see `rustain team log`
or `/artifacts` for ids), an unusable summary, or a local fault.

### `rustain peer revoke <alias-or-peer-id> [--now]`

Removes a peer from this host and journals the removal. Accepts an alias, or a
peer id that a roster pin or a pairing names. The target is resolved under one
lock against **both owners**; a fence is recorded durably before anything is
removed (so a pairing that is still being completed cannot save itself
afterwards), and then your pin, the pairing and its saved route are removed
together. Success is reported only after the fence and both removals are
durable. If the roster, the pairing journal or the migration record cannot be
read, or the target is the alias of one peer and the key of another, it refuses
and changes nothing. A revoke interrupted by a crash is finished by the next
pairing command or daemon start. There is no way to remove only your pin while
a pairing stands; ending a pairing that is still being set up (an abort or a
*no* at the comparison) removes nothing of yours.

Because admission is re-evaluated per inbound frame, the revoked peer's
**next frame is refused, with no restart**. That is all revocation does: it
does not close an open connection, does not unsend frames already delivered,
and does not rotate keys.

`--now` is accepted for compatibility with the planning text and changes
nothing — the CLI prints a note saying so. An unrecorded target writes
nothing: revocation never manufactures a record of removing something that
was not there.

> One-exchange pairing through a relay (`rustain pair`, paste a link, compare three
> words) is described in [relay-pairing.md](relay-pairing.md).

## A first connection

```bash
# Host A — mint a ticket and hand the blob to one person
rustain peer invite --name "laptop-b"

# Host B — import it; compare the fingerprint out of band, then confirm
rustain peer add laptop-a <blob>

# Host B — prove the reach
rustain peer ping laptop-a

# Host B — share one artifact's handle into a thread
rustain peer share laptop-a <artifact-id> --topic arch-review

# Host A — end access; their next frame is refused
rustain peer revoke laptop-b
```

Admission is directional — a pin says who may reach *this* host — and
`ping` dials only peers pinned locally with an address on file, so two-way
reach means both hosts mint and import each other's tickets, and both
tickets must be minted while an address is configured (or the address
supplied by another route).
