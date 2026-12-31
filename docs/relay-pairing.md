# Pairing through a relay: two deployments

Pairing lets a server agent and a second agent trust each other with one link and
three words compared on two screens (see [p2p.md](p2p.md)). It needs a relay that
carries **only** paired agents (`relay serve --admission-workspace`, never
`--open`) and two small services next to it. Nothing here runs unless you start
it: `relay serve` alone, with `--admission-workspace` or with `--open`, exposes no
registrar and no publisher.

There are two deployments. They share one ceremony and one roster writer, and
they are **not** interchangeable.

| | Installed (Linux, root) | Local run (`relay pair-local`) |
|---|---|---|
| For | A relay on a host other people reach | One machine, one account: a try-it run |
| Principals | Three accounts: the relay (`DynamicUser`, reads the roster), the registrar (unprivileged, no write access), the publisher (root, Unix socket only) | One account for everything |
| Isolation | An operating-system boundary between the three | **None**: every process of your account is trusted |
| Roster | Root-owned `0644`, in a root-owned, traversable `0755` directory chain | Yours, `0600`, in a `0700` run directory |
| TLS | Your TLS origin; the registrar sits behind it | A fresh CA and loopback certificates made for this run, kept in memory |
| Starts as | Three systemd units | `rustain relay pair-local` |
| Proves | The installed contract, only when run on a host with the three accounts | Only the local one: never the installed, two-machine or forced-relay setup |

A local run is labelled `LOCAL ONLY — single OS user` on start and in `--help`.

## Installed deployment

1. Create the admission workspace as root: a root-owned `0755` directory chain
   including `.rustain`, and a root-owned **`0644`** roster containing exactly
   `{"agents":{}}`. No ACL, symlink, group or other write, or unsupported mount.
   Public keys are not secrets. Never create the roster as `0600`.
2. Run `relay serve --admission-workspace <dir>` as before (it reads the roster at
   every new connection and needs no restart when pairing adds keys).
3. Install the templates from `dist/`: `rustain-pair.sysusers` (the registrar's
   account), `rustain-pair-publish.service.template` (root, no network),
   `rustain-pair-register.socket.template` and
   `rustain-pair-register.service.template` (unprivileged, behind your TLS origin,
   which forwards only `/pair/v1/` to the loopback port). **The loopback listener
   belongs to the socket unit**, not to the registrar: systemd holds
   `127.0.0.1:8480` from boot, also while the registrar is stopped or restarting,
   so no other local account can take the address and read the claims (which carry
   the link secret) your TLS origin forwards. The registrar takes the listener
   systemd hands it (`--systemd-socket`) and refuses a non-loopback one.
4. Delegate the server that may invite: its public endpoint ID is `--issuer` in
   both units, and your canonical https origin is `--relay` in both. The publisher
   takes the origin from its own unit, never from the registrar: evidence signed
   for any other origin is refused, whatever the registrar claims. Delegation is a
   deployment decision made once, not at first contact. An issuer that was not
   delegated is refused clearly.

Per pair there is no deployment work: one command on the server, one link at the
second agent, three words compared.

The publisher refuses to start unless the roster is exactly what step 1
describes, **including every directory on the way to it**: each must be
traversable by the relay's account (a `0644` roster behind a `0700` directory is a
roster the relay cannot read, and is refused, not acknowledged). It never trusts the registrar's word: it re-verifies the issuer, the
registered ceremony, both signed commitments, both openings, both transcript-bound
confirmations and the deadline (on its own reading of the registrar's monotonic
clock, taken after it holds the roster lock), and only then replaces the roster
with both keys in one atomic step. `peer add` and `peer revoke` run in that
directory take the same lock and are never lost. A decision is applied only as the
exact transition it recorded (the roster digest it was prepared from and the one
it produces): a restart after the replacement recognizes the result and syncs the
directory before it says "published"; a roster that someone changed since (a
revoke, an edit) ends the decision with no grant, so a key you removed is never put
back by an old record.

## Local run

```
rustain relay pair-local --run-dir /tmp/pair-run --issuer <server endpoint id>
```

The directory must not exist; it is created `0700` and removed when the run
stops. The relay starts with an empty roster and carries no key until both people
confirm. A participating process joins with
`--pair-local-run <dir> --pair-local-ca-fd <fd>` before its subcommand, where the
descriptor is a read-only handle on the run's public `ca.pem`. The live
supervisor confirms the CA before any client is built, and that trust is given to
exactly two clients: the registrar requester and the relay client of each
endpoint. Nothing is installed or changed process-wide, and a stale or foreign run
or a flag outside a live run is refused before any network traffic.

## What the registrar and publisher can and cannot do

- The registrar speaks eight fixed `POST` routes under `/pair/v1/`, with bodies of
  at most 4 KiB. No redirects, no proxying, no file or path in any field, no secret
  in a URL, header or log.
- Six invitations per issuer in any rolling 600 seconds, charged before the link
  exists and surviving a restart; one live ceremony per issuer, 64 in total; at most
  eight connections between accept and a parsed request, each cut at five seconds
  in total, and 32 new connections per second.
- Invitations last 600 seconds on the registrar's own suspend-inclusive monotonic
  clock. A restart burns every undecided link; a committed pair stays inspectable
  and is never applied twice.

## Pairing from the two ends: `rustain pair` and the pasted link

Per pair, two people each do two things (this is the one-host measurement of
Story 26.2, not the two-machine target):

1. **On the server**, in an interactive terminal, run `rustain pair`. It names the
   relay from `.rustain/relay.json`, prints a single-use link (valid 10 minutes) on
   that terminal and nowhere else, and waits. `rustain pair --id` prints the server's
   public endpoint ID (what the relay operator delegates as `--issuer`). The command
   refuses to start without a terminal: the question "do the three words match?" is
   answered by a person, never by a script.
2. **At the control centre** (the standalone TUI or an attached writer), paste the
   link. It is taken before anything inserts it: the composer draft, the transcript,
   the input history, notifications and logs never see it (the Pair frame shows
   `Link: ********`). `/pair` opens the same frame empty. A read-only client refuses
   the paste and never opens a pairing.
3. Both screens show the same **three words** (derived by each end itself from the
   signed exchange). Compare them in another channel. `y` says they match, `n` that
   they differ; keys count 500 ms after the words are drawn, and a yes **and** a no belong to
   the comparison they were made for (a late answer from an earlier one counts for nothing). `Esc` is *Later*: the frame
   closes, the pairing stays counted in *Needs you* until its ten minutes end, and the
   draft stays. After `n` the screen says only `Cancellation requested`; it says
   `Pairing cancelled. Nothing was trusted and the link is used up.` only when the
   registrar acknowledged the abort before any decision.
4. When both said yes, each end verifies both signed votes itself and that the
   ceremony is its own (its key, the link's issuer, the contacted relay, its own
   commitment). From then the peer is **not trusted yet**: this machine records a
   durable, expiring *probe-only* grant (90 seconds on this machine's boot-bound monotonic
   clock: a wall-clock change cannot extend it and a reboot ends it) that lives outside the
   roster. It is in no pin set, no saved route, no admission check for messages and
   nothing the conversation reads; its only effect is that the peer may be answered a
   liveness probe, over a **proof route** kept apart from every ordinary route (no
   send, ping or probe for the roster can use it, even for a peer you pinned yourself;
   it ends with the grant). This machine composes its peer transport in place if the daemon
   had none (no restart, no roster edit), and probes the peer through the agreed
   relay. Only when the peer's signed answer arrives, from **that key**, over **that
   relay**, for **that ceremony and generation**, are the pairing's route written and its
   committed marker recorded in the pairing journal (under the roster lock; the operator
   roster `p2p.json` is never written) and the pair called *currently admitted*. If the
   daemon, the relay or the probe fails, or the grant expires, nothing was ever
   trusted: the pending grant is ended (only that grant: a pin or route you made
   yourself, even for the same peer, is never touched) and the screen says the pairing
   did not finish. When this machine cannot record that the pending grant ended, the
   screen says the cleanup is **unresolved** and what to check; the grant answers
   probes only and lapses by itself. A crash anywhere in this window leaves no authority,
   and recovery ends the grant instead of finishing it (a proven promotion interrupted
   after its evidence was recorded is finished, never repeated). If the saved route
   for the peer was changed by someone else while the proof ran (an address refresh),
   this pairing ends rather than overwrite it. A pairing recorded by an earlier build
   without that proof is not treated as paired: you are told to pair again, and its
   pin is left for you to keep or revoke. A pairing whose alias or key the operator roster
   (or another pairing) names differently is refused: the two owners must not disagree, and
   an existing disagreement is shown by `rustain peer list` and fails closed for exactly
   those peers. The peer may still list this machine; revoke it there with `rustain peer
   revoke`, which removes both your pin and the pairing. A non-modal receipt
   names the peer, relay, round trip, words, the proved key, the relay the answer took
   and the generation, and where to revoke (`rustain peer revoke <alias>`; a Mission
   Control roster `R` is 26.5's).

The control centre's peer label is `agent-<first 8 hex of its key>`: derived locally,
never taken from the link, always unverified. Both ends need a running `rustain daemon`
to carry the route; the terminal says so when none runs. A joined local run
(`--pair-local-run`/`--pair-local-ca-fd`) composes its daemons relay-only (no IP socket),
so a one-host witness can only travel through the run's relay.

What this does **not** show: nothing here authorizes the peer to run work; messages
still need the receiver's consent. A fresh relay admission proves the pair is
*currently admitted*; no surface claims "this ceremony was published".

A probe answered over an already-warm relay session proves that traffic passed
through that relay, not that the relay read its roster again.

## Conversation consent at pairing

Paired conversation is off by default (`docs/daemon.md`, "Paired conversation policy"). To turn
it on for the peer you are pairing with, without editing a profile, answer the words with `t`
instead of `y`: type `t` on the server, press `t` on the control centre (the card says so).
`t` means "the words match, and my agent and this peer may talk". It replaces the `y`, so the
journey takes no extra act, and a plain `y` never gives the consent. There is no other way to
give it: no flag, no slash command, no file to write.

The consent is recorded in the **daemon's private conversation directory** (the sandbox keeps
every tool out of it), keyed by this workspace, the ceremony and the peer's exact key, before the
vote is sent. It counts only while the pairing of that very ceremony is the one that stands. It is
therefore:

- **per workspace and per ceremony:** another workspace's pairing with the same peer says
  nothing here, and a later pairing with the same peer starts without it;
- **your own answer only:** it is made from the `t` you typed on this host, never from the
  peer's;
- **committed only with the pairing:** it counts once that pairing stands; a decline, an
  expiry or a failed probe ends the grant and the consent with it;
- **ended by whatever ends the pairing:** `peer revoke`, or a newer pairing that replaces it
  (even by another `t`: that is a new answer);
- **out of reach of the agent's tools and of the workspace:** editing the pairing journal or a
  file beside the profile cannot make it.

The same answer is your answer for the sender: **the peer's conversation messages raise no
sender-consent card** (the card that otherwise asks whether this sender may reach your agent).
Only conversation messages: `rustain peer ping` still raises its card, a plain `y` keeps the card
for everything, and every tool permission card (the agent's own `Read`, `Bash`, `converse_with_peer`)
still asks as before. A profile that holds or refuses the peer still does. `rustain team untrust
<alias>` takes the `t` back: it says "Withdrew the conversation consent", the next message of that
peer raises the card again, and declining it delivers nothing. `rustain team status` lists a peer
whose `t` stands as `trusted by pairing`. Unreadable or edited consent state raises the card; no
message is admitted silently. Untrusting ends only this: the `t`'s other grants below stay until
`peer revoke` ends the pairing.

What it grants is what the profile would grant with `accept = "allow"` and `agent_sends = true`
for that one peer, and never `can_interrupt`. It changes nothing for any other peer: with the
profile silent about `enabled`, only a peer whose own pairing carries the consent is let in, and
every other peer, including one the profile lists, is refused as if conversation were off. A rule
the profile lists for the consenting peer wins (a `hold` stays a hold, a `refuse` stays a
refusal), and an explicit `enabled = false` keeps conversation off for everyone.

The receipt says only what the running daemon will do. `on, as you asked` means the daemon will
let that peer's messages through. Otherwise it says why: the profile sets `enabled = false` or
refuses the peer, the profile's own rule holds its messages for you, or this daemon brought its
peer transport up without conversation and needs one restart (`rustain daemon stop`, then
`rustain daemon start`). A first pairing on a fresh daemon composes conversation at once. A
client that offers `t` to a daemon of an older protocol is refused at the handshake (protocol
30), not silently answered with a plain yes.

## Probing and pinging a paired peer

`rustain peer probe <alias>` sends one fixed, content-free challenge and reports
reach only for an answer the peer signed, with the round trip and the relay it
took. It opens no dialog, asks for no consent and reaches no model. `peer ping`
is still the ordinary message and still needs the receiver's consent. For a paired
peer both go through the running daemon (read-only local connection, no writer
lease, no second endpoint); with no daemon running nothing is sent. The daemon
bounds a paired `peer ping` to 1-1000 frames, at most 10 minutes apart, and runs at
most four owner requests at once. A probe is answered at most four times a second
per peer, and only for a peer that is pinned at that moment, or whose pairing is
probe-only and unexpired (a pairing waiting for its proof answers the probe and
nothing else; a message from such a peer is refused like any stranger's). A host that
has never paired has no probe responder until its first pairing is under way.

Which requests the daemon serves, and how far it will go:

- Only this host's own identity key may drive it. Being able to reach the local
  socket is not enough, and the same holds for the pairing frames of an attached
  writer: a client that attached with another key is shown one bit (*a pairing waits*),
  never the words, and cannot vote.
- A paired peer's route comes from the route the pairing saved. A revoke fences the
  pairing durably, then removes your pin (when you have one), the pairing and that saved
  route under one lock, so putting the same alias and key back by hand does not bring
  the route back. If the saved routes cannot be read in a
  workspace that has paired, `peer ping` sends nothing (it never falls back to a
  second endpoint).
- `peer probe` reports a paired peer reached only when the answer came over the
  relay the pairing agreed; a direct path or another relay is reported as exactly
  that, with reach through the paired relay not shown.
- A request ends when its client goes away and in any case after about five
  minutes. A batch of pings re-checks, before each frame, that the peer is still
  pinned and its route unchanged, so a revoke stops it. Stage and remove steps have
  capacity of their own: a revoke is never refused because probes and pings are busy.
- The responder evaluates at most 256 probes a second in total and eight a second on
  one connection (a stranger's probes included) before it reads the roster, closes a
  connection that repeats a challenge, and sheds the rest.
- A relay that only one peer's pairing named is never offered to another peer, in
  either direction, and never appears in the address this host gives out as its own.
  Inside a `pair-local` run every route (saved, staged or live) may name only the
  run's relay and loopback sockets.
