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
3. Install the three templates from `dist/`: `rustain-pair.sysusers` (the registrar's
   account), `rustain-pair-publish.service.template` (root, no network) and
   `rustain-pair-register.service.template` (unprivileged, behind your TLS origin,
   which forwards only `/pair/v1/` to its loopback port).
4. Delegate the server that may invite: its public endpoint ID is
   `--issuer` in both units. Delegation is a deployment decision made once, not
   at first contact. An issuer that was not delegated is refused clearly.

Per pair there is no deployment work: one command on the server, one link at the
second agent, three words compared.

The publisher refuses to start unless the roster is exactly what step 1
describes. It never trusts the registrar's word: it re-verifies the issuer, the
registered ceremony, both signed commitments, both openings, both transcript-bound
confirmations and the deadline (on its own reading of the registrar's monotonic
clock, taken after it holds the roster lock), and only then replaces the roster
with both keys in one atomic step. `peer add` and `peer revoke` run in that
directory take the same lock and are never lost.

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

## Probing and pinging a paired peer

`rustain peer probe <alias>` sends one fixed, content-free challenge and reports
reach only for an answer the peer signed, with the round trip and the relay it
took. It opens no dialog, asks for no consent and reaches no model. `peer ping`
is still the ordinary message and still needs the receiver's consent. For a paired
peer both go through the running daemon (read-only local connection, no writer
lease, no second endpoint); with no daemon running nothing is sent. The daemon
bounds a paired `peer ping` to 1-1000 frames, at most 10 minutes apart, and runs at
most four owner requests at once. A probe is answered at most four times a second
per peer, and only for a peer that is pinned at that moment. A host that has never
paired has no probe responder until its first pairing is staged.
