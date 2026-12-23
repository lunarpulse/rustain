//! `peer` CLI subcommand family (Story 18.4b, FR157 / FR158).
//!
//! The **operator surface** over the transport substrate Story 18.4 shipped.
//! 18.4 landed `PeerTransport`, the iroh adapter, `p2p_config.rs`, `P2pPeerSpec`
//! and the pure `peer_dial` admission core, and no dedicated operator surface at
//! all. These verbs are that surface.
//!
//! # One core, two faces
//!
//! `rustain peer …` and the TUI's `/peer …` both parse into the same decision
//! cores ([`crate::domain::services::peer_admission`]) and render the same
//! strings ([`rows`]), dispatched through the same effect shell
//! (`infrastructure::runtime::peer_bridge`). ⛔ Two cores is the defect; the
//! faces differ only in how a confirm is taken and where output lands.
//!
//! # This surface writes `.rustain/p2p.json`, ⛔ never `.rustain/a2a.json`
//!
//! `ADR-18-4-01` D4 keeps the two apart so an A2A `allow` cannot open the
//! transport. No `A2aPeerSpec` value enters any verb here, and no resolver
//! shared with the A2A roster is called: an alias that exists only in the A2A
//! config must not resolve to a transport target it was never in.
//!
//! # ⛔ Not in this cut
//!
//! No tier, plan, edition or posture — no such mechanism exists in the tree.
//! Nothing cryptographic beyond Ed25519 signature checking.
//!
//! ⚠ **Two denials that stood here are false since Story 18.4c. They are
//! amended in the commit that falsifies them, ⛔ not quietly deleted.**
//!
//! * *"No relay of any kind."* — the endpoint now composes one of three relay
//!   modes (`disabled`, `default`, `configured`), and `disabled` is still what
//!   an install with no `.rustain/relay.json` gets. What stays true is
//!   narrower and worth saying: a relay a **peer** names is a claim, recorded
//!   and rendered, and dialed only if the operator already configured it.
//! * *"No connection-state indicator — this transport observes none."* — it
//!   observes exactly one thing, exactly once: how a single frame travelled,
//!   reported beside the verdict that frame received (`UX-DR-PT-12`). ⛔ Still
//!   no standing connection state on the roster — `peer list` binds no
//!   transport, so it has nothing to report and reports nothing.

use clap::Subcommand;

pub mod add;
pub mod invite;
pub mod list;
pub mod ping;
pub mod probe;
pub mod revoke;
pub mod rows;
pub mod send;
pub mod share;
pub mod show;

/// `peer` subcommand actions. Declared beside its handlers, mirroring
/// `cli/team/mod.rs` and `cli/session/mod.rs`.
#[derive(Subcommand, Debug, Clone)]
pub enum PeerAction {
    /// Mint a ticket that lets one person reach this host, and print it.
    ///
    /// The copyable ticket is the artifact. It carries this host's network
    /// addresses and an expiry, and it grants reach rather than authority —
    /// hand it to one person. Read-only and offline-safe.
    Invite {
        /// How long the ticket stays usable: `30m`, `12h`, `7d`, or a second
        /// count. Defaults to 24h.
        #[arg(long)]
        ttl: Option<String>,
        /// Also render the same ticket as a QR, when the terminal is large
        /// enough for a complete code. Below that it names the requirement and
        /// prints the ticket only.
        #[arg(long)]
        qr: bool,
        /// A name to suggest to the recipient. Advisory: they choose the alias
        /// their own config records.
        #[arg(long)]
        name: Option<String>,
    },
    /// Import a ticket under an alias you choose, after confirming a fingerprint.
    ///
    /// Requires an interactive terminal: the confirm is the trust gate and there
    /// is no flag that skips it. An expired or altered ticket refuses with its
    /// own reason and writes nothing. A ticket offering a different key for an
    /// alias you already pinned refuses and shows both fingerprints.
    Add {
        /// The alias this peer gets in `.rustain/p2p.json`. You choose it; a
        /// name suggested by the ticket is never adopted for you.
        alias: String,
        /// The ticket blob, as printed by `peer invite`.
        ticket: String,
        /// Accept a claimed address that points into this machine or this local
        /// network. Two hosts on one machine need it; a ticket from a stranger
        /// naming your own loopback or metadata endpoint does not.
        ///
        /// ⛔ This is not a confirm bypass. The fingerprint confirm still
        /// happens and there is still no flag that skips it.
        #[arg(long)]
        allow_local_addresses: bool,
    },
    /// Send one signed frame to a pinned peer and report what they said.
    ///
    /// The first verb that actually reaches another host. It resolves the alias
    /// to its pinned key and its address on file, sends a frame, and prints the
    /// answer the peer gave — or says the outcome is unknown when none came
    /// back. It grants nothing and carries no authority.
    ///
    /// For a peer you have paired, the frames go through the running daemon's own
    /// transport (it never opens a second endpoint), and the daemon accepts 1 to
    /// 1000 frames at most 10 minutes apart; the receiver's consent still applies.
    Ping {
        /// The alias to reach, as recorded by `peer add`.
        alias: String,
        /// How many frames to send on one connection. Defaults to 1.
        ///
        /// More than one exists so an operator can watch a revocation take
        /// effect between frames on a connection that is already open.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// How long to wait between frames: `500ms`, `2s`, or a millisecond
        /// count. Ignored when `--count` is 1.
        #[arg(long)]
        interval: Option<String>,
    },
    /// Ask whether a pinned peer is there, without sending it a message.
    ///
    /// Sends one fixed, content-free challenge through the running daemon's
    /// transport and reports reach only for an answer the peer authenticated, with
    /// its measured round trip and the relay path it took. No dialog opens, no
    /// consent is asked and no model is involved; `peer ping` remains the ordinary
    /// message. Needs the daemon running (it never opens a second endpoint) and
    /// takes no writer lease.
    Probe {
        /// The alias to probe, as recorded by `peer add` or a pairing.
        alias: String,
    },
    /// Send one message to a paired peer's agent and follow what becomes of it.
    ///
    /// The message is read from standard input. By default it is plain text
    /// (steer); `--ask agent|operator` asks a question, `--reply-to THREAD/MESSAGE`
    /// answers one, and the two cannot be combined. The command streams short,
    /// body-free lines (ids and receipts, each worded at the strength its evidence
    /// earned) until the attempt settles or the deadline passes. It never takes the
    /// writer lease, never decides a message the receiver holds, and never resends:
    /// `unknown` means it may have arrived. Needs the daemon running and a confirmed
    /// pairing, and does nothing unless both hosts have enabled conversation.
    Send {
        /// The alias to send to, as recorded by a pairing.
        alias: String,
        /// When the receiver reads it.
        #[arg(long, value_enum, default_value = "steer")]
        mode: send::ModeArg,
        /// Ask a question of the peer's agent or its operator.
        #[arg(long, value_enum, conflicts_with = "reply_to")]
        ask: Option<send::AskArg>,
        /// Answer an open ask, as THREAD/MESSAGE.
        #[arg(long, value_name = "THREAD/MESSAGE", conflicts_with_all = ["ask", "thread"])]
        reply_to: Option<String>,
        /// Continue a thread of your own naming (default: a new thread).
        #[arg(long)]
        thread: Option<String>,
        /// How long to keep following, in seconds.
        #[arg(long, default_value_t = send::DEFAULT_WAIT_SECS)]
        wait: u64,
    },
    /// Share one room artifact's signed handle into a Topic with a pinned peer.
    ///
    /// ⚑ **A handle, never a body.** What crosses is a signed reference — the
    /// artifact id, its content hash, its producer, and a ≤240-byte summary.
    /// The artifact's contents stay on this host. The peer's agent reads the
    /// summary as *tainted* context: attribution, never truth.
    ///
    /// ⛔ Disclosure is an explicit operator act. Nothing auto-shares: a Topic
    /// gains a handle only when someone runs this verb.
    Share {
        /// The alias to share with, as recorded by `peer add`.
        alias: String,
        /// The room artifact whose handle is shared. `rustain` prints artifact
        /// ids in `/artifacts`.
        artifact: String,
        /// The Topic to share into. A Topic is a correlation id — teammates use
        /// the same string to share one thread of architecture context.
        #[arg(long)]
        topic: String,
        /// A ≤240-byte human summary. Defaults to a line derived from the
        /// artifact's own kind and producer. ⛔ Refused, never truncated: a
        /// shortened summary is a different claim than the one signed.
        #[arg(long)]
        summary: Option<String>,
    },
    /// Show the transport roster from `.rustain/p2p.json`.
    ///
    /// Configuration, not connection status. Read-only and offline-safe.
    List {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Print one entry's pinned key and peer id in full.
    ///
    /// Both are printed whole: the short form used in rows is a recognition aid,
    /// not a comparison aid.
    Show {
        /// The alias to show.
        alias: String,
    },
    /// Remove a peer from this host: its operator pin and its pairing, together.
    ///
    /// The target is resolved against both owners under one lock and a fence is
    /// recorded before anything is removed; success is reported only after the
    /// fence and both removals are durable. Their next frame is refused with no
    /// restart. It does not close an open connection and does not reach anything
    /// already delivered. A source that cannot be read, or a target that names two
    /// peers, refuses and writes nothing.
    Revoke {
        /// An alias, or a peer id that a configured entry derives.
        target: String,
        /// Accepted for compatibility; changes nothing, because every frame is
        /// checked on arrival.
        #[arg(long)]
        now: bool,
    },
}
