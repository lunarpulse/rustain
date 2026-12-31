//! The scripted provider of a try-it run: the Anthropic Messages stream, on loopback.
//!
//! One listener per actor, each bound to `127.0.0.1:0`. Every actor of a run points its
//! `ANTHROPIC_BASE_URL` at its own listener, so which actor is asking is the port, never a
//! credential, and no request is ever matched to a script by anything but the actor that
//! made it. The number of actors is the number of scripts: two for the control-centre pack,
//! three or four for a room, with no assumption about pairs.
//!
//! Each actor has its own random key for the run ([`Responder::key`]), its `ANTHROPIC_API_KEY`:
//! a request without it is answered 401 and neither counted nor able to stop the run, so
//! another local process can neither take a turn nor end the run.
//!
//! A request is answered from the actor's own cursor over its scripted turns. The turn is
//! served only when the scripted `expect` is in the last user text of the request. Anything
//! else the script does not expect (no turn left, an `expect` that is not there, a fact or
//! alias that is not known yet, a reply with no single open ask, a path or body that is not
//! the Anthropic wire) **stops the whole run** with a named reason ([`Stop`]): the request is
//! answered with a scene-desync error event, the cursor does not move, and every later
//! request is answered the same way. Nothing here ever makes up an answer or falls back to
//! one.
//!
//! The served bytes are those of `tests_tui/fixtures/scene_provider.py` (story 26.7, Rule 6):
//! the same SSE frames, the same boot health check, title call and model probes, which
//! consume no turn. `tests/try_pack_provider.rs` runs both on the same scenes and compares
//! them. Two things differ on purpose and are pinned there: the desync message carries no
//! text of the request, and object keys are written in sorted order (the shipped scenes
//! write them that way, so the bytes agree).
//!
//! A request is recorded by count and match ([`Seen`]), never with its text: the ledger holds
//! the actor, the turn, whether it matched, how many tool results it carried and the ids of
//! the peer messages it held, and nothing else. This module writes no log line.
//!
//! RR-267-2 and RR-267-3 are bound here, at serving time. In `converse_with_peer` the scene's
//! `peer` names an *actor*; the responder swaps in that actor's alias on the speaker's roster
//! ([`Bindings::bind_alias`]). A `reply` carries no `reply_to` in the scene; the responder
//! fills `THREAD/MESSAGE` from the one open ask in the request, and none or several is a stop.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use parking_lot::{Mutex, MutexGuard};
use std::time::Duration;

use rand_core::{OsRng, RngCore};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::model::{ContentBlock, Operand, ROOM_ACTORS, Scene, Turn};
use super::room_catalog::RoomPlan;

/// The model-facing conversation tool whose `peer` and `reply_to` the responder binds.
pub const CONVERSATION_TOOL: &str = "converse_with_peer";

const TITLE_SYSTEM_PREFIX: &str = "Generate a concise title";
const TITLE_TEXT: &str = "Scene capture";
const PEER_OPEN: &str = "[peer message from ";
/// The most requests one run records. A run that asks for more is not the script, and stops.
const MAX_LEDGER: usize = 2048;
/// Longest method and path a stop may name; anything else is named by its length.
const MAX_SHOWN: usize = 64;
/// Longest thread or message id, and sender label, of a peer block.
const MAX_ID: usize = 64;
const MAX_LABEL: usize = 80;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// How long one connection may take to deliver its request.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a held turn waits for its release before the run stops, unless
/// [`Responder::set_hold_bound`] says otherwise.
const HOLD_BOUND: Duration = Duration::from_secs(60);
/// How long a release waits for the provider to take it.
const ACK_BOUND: Duration = Duration::from_secs(10);

/// One actor's scripted turns, in the order the actor asks for them.
#[derive(Debug, Clone)]
pub struct ActorScript {
    pub actor: String,
    pub turns: Vec<Turn>,
}

/// The scripts of every scene in a control-centre plan, one per actor (`hq`, `srv`), each
/// scene's turns after the previous scene's. A prerequisite appears once in a plan, so its
/// turns are scripted once.
#[must_use]
pub fn scripts_for_scenes(plan: &[&Scene]) -> Vec<ActorScript> {
    let mut hq = Vec::new();
    let mut srv = Vec::new();
    for scene in plan {
        for (actor, persona) in scene.personas.present() {
            let turns = match actor {
                super::model::Actor::Hq => &mut hq,
                super::model::Actor::Srv => &mut srv,
            };
            turns.extend(persona.turns.iter().cloned());
        }
    }
    vec![
        ActorScript {
            actor: "hq".to_owned(),
            turns: hq,
        },
        ActorScript {
            actor: "srv".to_owned(),
            turns: srv,
        },
    ]
}

/// The scripts of every scene in a room plan, one per room actor, in actor order.
#[must_use]
pub fn scripts_for_room(plan: &RoomPlan<'_>) -> Vec<ActorScript> {
    let mut scripts: Vec<ActorScript> = ROOM_ACTORS
        .iter()
        .map(|name| ActorScript {
            actor: (*name).to_owned(),
            turns: Vec::new(),
        })
        .collect();
    for scene in plan.scenes() {
        for (actor, persona) in scene.personas.present() {
            if let Some(script) = scripts.iter_mut().find(|s| s.actor == actor.as_str()) {
                script.turns.extend(persona.turns.iter().cloned());
            }
        }
    }
    scripts
}

/// What a run learns while it plays and the responder needs: facts a step captured, and the
/// alias an actor gave a paired peer. Cloning shares the table.
#[derive(Debug, Clone, Default)]
pub struct Bindings {
    table: Arc<Mutex<BindingTable>>,
    /// Woken whenever a hold is released.
    released: Arc<tokio::sync::Notify>,
    /// Woken whenever the provider took a release (or gave the hold up).
    acked: Arc<tokio::sync::Notify>,
}

/// Where the claimed request of one hold is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldState {
    /// Claimed and waiting for its release.
    Held,
    /// A step released it; the provider has not taken it yet.
    Released,
    /// The provider took the release and is sending the turn.
    Taken,
    /// The request ended without being sent: the run stopped or the client left.
    Gone,
}

#[derive(Debug, Default)]
struct BindingTable {
    facts: BTreeMap<String, String>,
    aliases: BTreeMap<(String, String), String>,
    /// The turns the provider claimed and holds, by name: each name is one claimed request.
    holds: BTreeMap<String, HoldState>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl Bindings {
    /// Bind the actual tool result a scene's `fact` step captured. A name bound again takes
    /// the new value (a later scene may reuse a name).
    pub fn bind_fact(&self, name: &str, value: &str) {
        locked(&self.table)
            .facts
            .insert(name.to_owned(), value.to_owned());
    }

    /// Bind `alias` as the name `speaker`'s roster gives the actor `peer`.
    pub fn bind_alias(&self, speaker: &str, peer: &str, alias: &str) {
        locked(&self.table)
            .aliases
            .insert((speaker.to_owned(), peer.to_owned()), alias.to_owned());
    }

    /// A scene ended: its facts go, the aliases of the pairings stay. A fact is local to its
    /// scene, so a later scene that waits for one of the same name waits for its own. A hold
    /// that was released goes with it; one still waiting stays until its bound or the stop.
    pub fn end_scene(&self) {
        let mut table = locked(&self.table);
        table.facts.clear();
        table.holds.retain(|_, state| *state == HoldState::Held);
    }

    fn fact(&self, name: &str) -> Option<String> {
        locked(&self.table).facts.get(name).cloned()
    }

    fn alias(&self, speaker: &str, peer: &str) -> Option<String> {
        locked(&self.table)
            .aliases
            .get(&(speaker.to_owned(), peer.to_owned()))
            .cloned()
    }

    /// The provider claimed the turn held as `name` and has not sent it.
    /// `false` when a request already holds `name`: one name is one claimed request.
    fn engage(&self, name: &str) -> bool {
        let mut table = locked(&self.table);
        if matches!(
            table.holds.get(name),
            Some(HoldState::Held | HoldState::Released)
        ) {
            return false;
        }
        table.holds.insert(name.to_owned(), HoldState::Held);
        true
    }

    fn settle_hold(&self, name: &str, state: HoldState) {
        locked(&self.table).holds.insert(name.to_owned(), state);
        self.acked.notify_waiters();
    }

    /// Whether the turn held as `name` is claimed and still waiting for its release.
    #[must_use]
    pub fn is_held(&self, name: &str) -> bool {
        locked(&self.table).holds.get(name) == Some(&HoldState::Held)
    }

    /// Let the turn held as `name` go, and wait until the provider took the release and is
    /// sending it. `false` when it is not held now, or the provider did not take it (the run
    /// stopped, the client left or the bound passed).
    pub async fn release(&self, name: &str) -> bool {
        {
            let mut table = locked(&self.table);
            match table.holds.get_mut(name) {
                Some(state @ HoldState::Held) => *state = HoldState::Released,
                _ => return false,
            }
        }
        self.released.notify_waiters();
        let deadline = tokio::time::Instant::now() + ACK_BOUND;
        loop {
            let acked = self.acked.notified();
            match locked(&self.table).holds.get(name) {
                Some(HoldState::Taken) => return true,
                Some(HoldState::Gone) | None => return false,
                _ => {}
            }
            if tokio::time::timeout_at(deadline, acked).await.is_err() {
                return false;
            }
        }
    }

    fn hold_state(&self, name: &str) -> Option<HoldState> {
        locked(&self.table).holds.get(name).copied()
    }
}

/// Why the run stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopCause {
    #[error("the scene scripts {scripted} turn(s) for this actor and it asked for another")]
    NoMoreTurns { scripted: usize },
    #[error("the last user text does not contain {expected:?}")]
    ExpectMissing { expected: String },
    #[error("the fact `{name}` is not bound yet")]
    FactUnbound { name: String },
    #[error("the fact `{name}` is empty")]
    FactEmpty { name: String },
    #[error("no alias for the peer `{peer}` is known on this actor's roster")]
    AliasUnknown { peer: String },
    #[error("a reply needs exactly one open ask in the request; found {open}")]
    ReplyHandle { open: usize },
    #[error("a request the Anthropic wire does not make: {method} {path}")]
    UnknownPath { method: String, path: String },
    #[error("a request body that is not one JSON object")]
    UnreadableBody,
    #[error("a message request that is neither a turn, the boot health check nor the title call")]
    UnknownMessage,
    #[error("a scripted answer the client did not take")]
    Undelivered,
    #[error("the turn held as `{name}` was not released within its bound")]
    HoldTimeout { name: String },
    #[error("the listener failed: {0:?}")]
    Listener(io::ErrorKind),
    #[error("the run made more than {MAX_LEDGER} requests")]
    LedgerFull,
    #[error("the runner ended the run: {reason}")]
    Ended { reason: String },
}

/// The run stopped, and where: the first request the script did not expect.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{actor} turn {turn}: {cause}")]
pub struct Stop {
    pub actor: String,
    /// The turn the actor asked for (1-based); `0` when no turn was involved.
    pub turn: usize,
    pub cause: StopCause,
}

/// What one request was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// A model turn.
    Turn,
    /// The boot health check (no turn consumed).
    HealthCheck,
    /// The one-shot title call (no turn consumed).
    Title,
    /// A model-list or `models.dev` probe (no turn consumed).
    Probe,
    /// Anything else; the run stopped.
    Unexpected,
}

/// The id and intent of a peer message block a request held. Ids only: never its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerBlockRef {
    pub thread: String,
    pub message: String,
    /// The block's own intent field, e.g. `ask to the agent`, `text`, `reply to <message>`.
    pub intent: String,
}

/// One request, by count and match. It holds no text of the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub actor: String,
    /// This actor's request number, from 1.
    pub n: usize,
    pub kind: RequestKind,
    /// The turn served (1-based); `0` when none was.
    pub turn: usize,
    /// Whether the request got its scripted turn.
    pub matched: bool,
    /// How many tool results the last user message carried.
    pub tool_results: usize,
    /// The peer messages the request held, once each, in order of appearance.
    pub peer_blocks: Vec<PeerBlockRef>,
    /// The `THREAD/MESSAGE` handles the last user message's tool results said an ask was
    /// handed over as (`Handed over to <alias>: thread T message M.`). Ids only.
    pub handed_over: Vec<String>,
}

/// A peer block as parsed from a request: the public ids and intent, and the sender label the
/// product printed, which is only ever compared with an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    thread: String,
    message: String,
    intent: String,
    sender: String,
}

impl Block {
    fn public(&self) -> PeerBlockRef {
        PeerBlockRef {
            thread: self.thread.clone(),
            message: self.message.clone(),
            intent: self.intent.clone(),
        }
    }

    fn handle(&self) -> String {
        format!("{}/{}", self.thread, self.message)
    }

    /// Whether the product printed `alias` as the sender: the label is the alias, then, as
    /// the product renders it, its trust note.
    fn is_from(&self, alias: &str) -> bool {
        self.sender == alias
            || self
                .sender
                .strip_prefix(alias)
                .is_some_and(|rest| rest.starts_with(' '))
    }
}

struct Script {
    turns: Vec<Turn>,
    cursor: Mutex<usize>,
}

struct Shared {
    scene: String,
    scripts: BTreeMap<String, Script>,
    bindings: Bindings,
    stop: watch::Sender<Option<Stop>>,
    /// Held from "has the run stopped?" to the end of a claim, so no answer follows a stop.
    gate: Mutex<()>,
    keys: BTreeMap<String, String>,
    ledger: Mutex<Ledger>,
    /// The peer blocks each actor has been shown, in the order it was shown them.
    shown: Mutex<BTreeMap<String, Vec<Block>>>,
    /// What `GET /v1/models` answers.
    models: String,
    /// How long a held turn waits, in milliseconds.
    hold_bound_ms: std::sync::atomic::AtomicU64,
}

/// The Anthropic model list of `models`: `{"data":[],"has_more":false}` when there are none.
fn models_body(models: &[&str]) -> String {
    let data: Vec<Value> = models
        .iter()
        .map(|id| serde_json::json!({"id": id, "type": "model", "display_name": id}))
        .collect();
    serde_json::json!({"data": data, "has_more": false}).to_string()
}

#[derive(Default)]
struct Ledger {
    entries: Vec<Seen>,
    counts: BTreeMap<String, usize>,
}

impl Shared {
    /// Remember the blocks of a request and return every block the actor has been shown.
    fn remember(&self, actor: &str, blocks: &[Block]) -> Vec<Block> {
        let mut shown = locked(&self.shown);
        let known = shown.entry(actor.to_owned()).or_default();
        for block in blocks {
            if !known.contains(block) {
                known.push(block.clone());
            }
        }
        known.clone()
    }

    fn stopped(&self) -> Option<Stop> {
        self.stop.borrow().clone()
    }

    /// Stop the run, as one step with respect to every claim. The first stop wins.
    fn stop_run(&self, actor: &str, turn: usize, cause: StopCause) {
        let _gate = locked(&self.gate);
        self.set_stop(actor, turn, cause);
    }

    /// The first stop wins; later ones are only requests answered with it. The caller holds
    /// the gate.
    fn set_stop(&self, actor: &str, turn: usize, cause: StopCause) {
        self.stop.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(Stop {
                actor: actor.to_owned(),
                turn,
                cause,
            });
            true
        });
    }

    /// Record one request. The ledger is bounded: the request that would overflow it stops the
    /// run instead.
    fn record(&self, mut seen: Seen) {
        let full = {
            let mut ledger = locked(&self.ledger);
            if ledger.entries.len() >= MAX_LEDGER {
                true
            } else {
                let count = ledger.counts.entry(seen.actor.clone()).or_default();
                *count += 1;
                seen.n = *count;
                ledger.entries.push(seen);
                false
            }
        };
        if full {
            self.stop_run("run", 0, StopCause::LedgerFull);
        }
    }
}

/// The scripted provider of one run: a listener per actor, a ledger and a stop.
pub struct Responder {
    shared: Arc<Shared>,
    addrs: BTreeMap<String, SocketAddr>,
    stopped: watch::Receiver<Option<Stop>>,
    tasks: JoinSet<()>,
}

impl Responder {
    /// Bind one loopback listener per script and start serving.
    ///
    /// # Errors
    /// Two scripts for one actor, or a listener that cannot bind. Nothing is left running.
    pub async fn start(scene: &str, scripts: Vec<ActorScript>) -> io::Result<Self> {
        Self::start_listing(scene, scripts, &[]).await
    }

    /// [`Responder::start`] whose model list names `models`. The product picks the model of a
    /// delegated worker from the list its provider publishes, and a worker's route needs the
    /// window of a listed model; an empty list leaves it none.
    ///
    /// # Errors
    /// Two scripts for one actor, or a listener that cannot bind. Nothing is left running.
    pub async fn start_listing(
        scene: &str,
        scripts: Vec<ActorScript>,
        models: &[&str],
    ) -> io::Result<Self> {
        let mut table = BTreeMap::new();
        let mut listeners = Vec::new();
        for script in scripts {
            if table.contains_key(&script.actor) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("two scripts for the actor {}", script.actor),
                ));
            }
            listeners.push((
                script.actor.clone(),
                TcpListener::bind(("127.0.0.1", 0)).await?,
            ));
            table.insert(
                script.actor,
                Script {
                    turns: script.turns,
                    cursor: Mutex::new(0),
                },
            );
        }
        let (stop, stopped) = watch::channel(None);
        let keys = table
            .keys()
            .map(|actor| (actor.clone(), run_key()))
            .collect();
        let shared = Arc::new(Shared {
            scene: scene.to_owned(),
            scripts: table,
            bindings: Bindings::default(),
            stop,
            gate: Mutex::new(()),
            keys,
            ledger: Mutex::new(Ledger::default()),
            shown: Mutex::new(BTreeMap::new()),
            models: models_body(models),
            hold_bound_ms: std::sync::atomic::AtomicU64::new(
                u64::try_from(HOLD_BOUND.as_millis()).unwrap_or(u64::MAX),
            ),
        });
        let mut addrs = BTreeMap::new();
        let mut tasks = JoinSet::new();
        for (actor, listener) in listeners {
            addrs.insert(actor.clone(), listener.local_addr()?);
            tasks.spawn(accept_loop(listener, Arc::clone(&shared), actor));
        }
        Ok(Self {
            shared,
            addrs,
            stopped,
            tasks,
        })
    }

    /// Change how long a held turn waits for its release before the run stops.
    pub fn set_hold_bound(&self, bound: Duration) {
        self.shared.hold_bound_ms.store(
            u64::try_from(bound.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// The loopback address of `actor`'s listener.
    #[must_use]
    pub fn addr(&self, actor: &str) -> Option<SocketAddr> {
        self.addrs.get(actor).copied()
    }

    /// The `ANTHROPIC_BASE_URL` of `actor`.
    #[must_use]
    pub fn base_url(&self, actor: &str) -> Option<String> {
        self.addr(actor).map(|addr| format!("http://{addr}"))
    }

    /// The table of facts and aliases the run feeds the responder.
    #[must_use]
    pub fn bindings(&self) -> Bindings {
        self.shared.bindings.clone()
    }

    /// The key `actor` must present: its `ANTHROPIC_API_KEY`. Random for each run and actor.
    /// The port says which actor is asking; the key says only that the asker is of this run,
    /// so another local process cannot take a turn or stop the run.
    #[must_use]
    pub fn key(&self, actor: &str) -> Option<&str> {
        self.shared.keys.get(actor).map(String::as_str)
    }

    /// Why the run stopped, if it did.
    #[must_use]
    pub fn stopped(&self) -> Option<Stop> {
        self.shared.stopped()
    }

    /// End the run from outside, as a request the script did not expect would: nothing is
    /// served afterwards. The first stop is the one kept.
    pub fn stop(&self, cause: StopCause) {
        self.shared.stop_run("run", 0, cause);
    }

    /// A signal that changes to `Some` when the run stops, for the runner to wait on.
    #[must_use]
    pub fn stop_signal(&self) -> watch::Receiver<Option<Stop>> {
        self.stopped.clone()
    }

    /// Every request so far, in the order they were answered.
    #[must_use]
    pub fn seen(&self) -> Vec<Seen> {
        locked(&self.shared.ledger).entries.clone()
    }

    /// How many turns `actor` was served.
    #[must_use]
    pub fn served(&self, actor: &str) -> usize {
        self.shared
            .scripts
            .get(actor)
            .map_or(0, |script| *locked(&script.cursor))
    }

    /// How many turns `actor` still has scripted.
    #[must_use]
    pub fn remaining(&self, actor: &str) -> usize {
        self.shared
            .scripts
            .get(actor)
            .map_or(0, |script| script.turns.len() - *locked(&script.cursor))
    }

    /// Close every listener and connection and wait until they are gone.
    pub async fn shutdown(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}

/// A random key for one actor of one run.
fn run_key() -> String {
    let mut bytes = [0u8; 24];
    OsRng.fill_bytes(&mut bytes);
    format!("try-{}", hex::encode(bytes))
}

/// Equal strings, compared without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (x, y)| diff | (x ^ y))
            == 0
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, actor: String) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(serve_connection(stream, Arc::clone(&shared), actor.clone()));
                }
                Err(error) => {
                    shared.stop_run(&actor, 0, StopCause::Listener(error.kind()));
                    return;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

struct Request {
    method: String,
    target: String,
    /// The credential the client presented, as `x-api-key` or a bearer token.
    key: Option<String>,
    body: Vec<u8>,
}

enum Read {
    Request(Request),
    /// Headers or framing the Anthropic wire never uses.
    Malformed,
    /// The client left before a whole request arrived: not a request.
    Closed,
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    /// The turn is claimed but not sent until this hold is released.
    hold: Option<String>,
}

impl Reply {
    fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.as_bytes().to_vec(),
            hold: None,
        }
    }

    fn sse(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body,
            hold: None,
        }
    }
}

const fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Not Found",
    }
}

async fn serve_connection(mut stream: TcpStream, shared: Arc<Shared>, actor: String) {
    let read = tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream))
        .await
        .unwrap_or(Read::Closed);
    let (mut reply, delivered_turn) = match read {
        Read::Closed => return,
        // Framing the Anthropic wire never uses, before any credential could be read: refused,
        // not counted and not a stop. Only a client of this run can stop it.
        Read::Malformed => (Reply::json(400, r#"{"error":"unparseable request"}"#), 0),
        Read::Request(request) => {
            let authorized = request.key.as_deref().is_some_and(|presented| {
                shared
                    .keys
                    .get(&actor)
                    .is_some_and(|expected| same(presented, expected))
            });
            if authorized {
                answer(&shared, &actor, &request)
            } else {
                (Reply::json(401, r#"{"error":"unauthorized"}"#), 0)
            }
        }
    };
    if let Some(name) = reply.hold.take() {
        match hold_turn(&shared, &actor, &name, delivered_turn, &mut stream).await {
            Held::Send => {}
            Held::Instead(stopped) => reply = stopped,
            Held::ClientGone => {
                // The claimed turn was never received: the run must not go on over it.
                shared.stop_run(&actor, delivered_turn, StopCause::Undelivered);
                return;
            }
        }
    }
    let head = format!(
        "HTTP/1.0 {} {}\r\ncontent-type: {}\r\n\r\n",
        reply.status,
        reason_phrase(reply.status),
        reply.content_type
    );
    let written = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&reply.body).await?;
        stream.shutdown().await
    }
    .await;
    if written.is_err() && delivered_turn > 0 {
        // The turn was consumed and never received: the run must not go on over it.
        shared.stop_run(&actor, delivered_turn, StopCause::Undelivered);
    }
}

/// What became of a held request.
enum Held {
    /// A step released it and the provider took the release: send the claimed turn.
    Send,
    /// Send this answer instead (the run stopped).
    Instead(Reply),
    /// The client left while the request was held.
    ClientGone,
}

/// Wait until the step that owns the hold releases the turn `name`, the run stops, the client
/// leaves, or the bound passes (which stops the run). A stop wins over a release that is
/// already set: no script is sent after one.
async fn hold_turn(
    shared: &Shared,
    actor: &str,
    name: &str,
    turn: usize,
    stream: &mut TcpStream,
) -> Held {
    let bindings = &shared.bindings;
    if !bindings.engage(name) {
        shared.stop_run(
            actor,
            turn,
            StopCause::HoldTimeout {
                name: name.to_owned(),
            },
        );
    }
    let mut stopped = shared.stop.subscribe();
    let bound = Duration::from_millis(
        shared
            .hold_bound_ms
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let deadline = tokio::time::Instant::now() + bound;
    let mut byte = [0u8; 1];
    loop {
        let released = bindings.released.notified();
        if let Some(stop) = shared.stopped() {
            bindings.settle_hold(name, HoldState::Gone);
            let message = format!("the run has stopped: {stop}");
            return Held::Instead(Reply::sse(desync_sse(&message)));
        }
        if bindings.hold_state(name) == Some(HoldState::Released) {
            bindings.settle_hold(name, HoldState::Taken);
            return Held::Send;
        }
        tokio::select! {
            () = released => {}
            _ = stopped.changed() => {}
            read = stream.read(&mut byte) => {
                if matches!(read, Ok(0) | Err(_)) {
                    bindings.settle_hold(name, HoldState::Gone);
                    return Held::ClientGone;
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                shared.stop_run(
                    actor,
                    turn,
                    StopCause::HoldTimeout { name: name.to_owned() },
                );
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_request(stream: &mut TcpStream) -> Read {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = find(&buf, b"\r\n\r\n") {
            break at;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Read::Malformed;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Read::Closed,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let Ok(head) = std::str::from_utf8(&buf[..head_end]) else {
        return Read::Malformed;
    };
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target)) = (request_line.next(), request_line.next()) else {
        return Read::Malformed;
    };
    let mut length = 0usize;
    let mut key = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Read::Malformed;
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Read::Malformed;
        }
        if name.eq_ignore_ascii_case("x-api-key") {
            key = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("authorization") && key.is_none() {
            let value = value.trim();
            key = value
                .get(..7)
                .filter(|scheme| scheme.eq_ignore_ascii_case("bearer "))
                .map(|_| value[7..].trim().to_owned());
        }
        if name.eq_ignore_ascii_case("content-length") {
            match value.trim().parse::<usize>() {
                Ok(parsed) if parsed <= MAX_BODY_BYTES => length = parsed,
                _ => return Read::Malformed,
            }
        }
    }
    let method = method.to_owned();
    let target = target.to_owned();
    let mut body = buf.split_off(head_end + 4);
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Read::Closed,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(length);
    Read::Request(Request {
        method,
        target,
        key,
        body,
    })
}

fn unexpected(actor: &str) -> Seen {
    Seen {
        actor: actor.to_owned(),
        n: 0,
        kind: RequestKind::Unexpected,
        turn: 0,
        matched: false,
        tool_results: 0,
        peer_blocks: Vec::new(),
        handed_over: Vec::new(),
    }
}

fn utility(actor: &str, kind: RequestKind) -> Seen {
    Seen {
        kind,
        matched: true,
        ..unexpected(actor)
    }
}

/// The reply, and the turn it delivers (`0` when it is not a scripted turn).
fn answer(shared: &Shared, actor: &str, request: &Request) -> (Reply, usize) {
    let path = request.target.split('?').next().unwrap_or_default();
    match (request.method.as_str(), path) {
        ("GET", "/v1/models" | "/models") => {
            shared.record(utility(actor, RequestKind::Probe));
            (Reply::json(200, &shared.models), 0)
        }
        ("GET", "/api.json") => {
            shared.record(utility(actor, RequestKind::Probe));
            (Reply::json(200, "{}"), 0)
        }
        ("POST", "/v1/messages") => message(shared, actor, &request.body),
        (method, path) => {
            shared.stop_run(
                actor,
                0,
                StopCause::UnknownPath {
                    method: shown(method, 16),
                    path: shown(path, MAX_SHOWN),
                },
            );
            shared.record(unexpected(actor));
            (Reply::json(404, r#"{"error":"unknown path"}"#), 0)
        }
    }
}

/// Text of a request that may name a stop: only when it is short and printable ASCII, else
/// by its length. A request is never echoed into a place a terminal reads.
fn shown(text: &str, max: usize) -> String {
    if text.len() <= max && text.bytes().all(|b| b.is_ascii_graphic()) {
        text.to_owned()
    } else {
        format!("({} bytes)", text.len())
    }
}

fn message(shared: &Shared, actor: &str, raw: &[u8]) -> (Reply, usize) {
    let body: Value = if raw.is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_slice(raw) {
            Ok(value @ Value::Object(_)) => value,
            _ => {
                shared.stop_run(actor, 0, StopCause::UnreadableBody);
                shared.record(unexpected(actor));
                return (Reply::json(400, r#"{"error":"unparseable body"}"#), 0);
            }
        }
    };
    let max_tokens = body.get("max_tokens").and_then(Value::as_u64);
    let streams = body.get("stream").is_some();
    if !streams && max_tokens == Some(1) {
        shared.record(utility(actor, RequestKind::HealthCheck));
        return (
            Reply::json(
                200,
                r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ),
            0,
        );
    }
    if !streams {
        shared.stop_run(actor, 0, StopCause::UnknownMessage);
        shared.record(unexpected(actor));
        return (Reply::json(404, r#"{"error":"unknown request"}"#), 0);
    }
    if is_title_call(&body) {
        shared.record(utility(actor, RequestKind::Title));
        return (Reply::sse(title_sse()), 0);
    }
    serve_turn(shared, actor, &body)
}

/// The product's one-shot title call: a 30-token budget, no tools and that system prompt.
fn is_title_call(body: &Value) -> bool {
    body.get("max_tokens").and_then(Value::as_u64) == Some(30)
        && body
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        && body
            .get("system")
            .and_then(Value::as_str)
            .is_some_and(|system| system.starts_with(TITLE_SYSTEM_PREFIX))
}

fn serve_turn(shared: &Shared, actor: &str, body: &Value) -> (Reply, usize) {
    let (haystack, tool_results) = last_user(body);
    let history = history_text(body);
    let blocks = peer_blocks(&history);
    let replied = replied_handles(body);
    // The product shows a peer message to the model once, in the request it wakes it with;
    // the later requests of that turn hold only a placeholder for it. An ask stays open for
    // the run until a reply names it, so the blocks an actor has been shown are remembered.
    let open_blocks = shared.remember(actor, &blocks);
    let mut seen = Seen {
        tool_results,
        peer_blocks: blocks.iter().map(Block::public).collect(),
        handed_over: handed_over(&haystack),
        ..unexpected(actor)
    };
    seen.kind = RequestKind::Turn;

    // "Has the run stopped?" and the claim are one step, and so is a stop: no answer follows one.
    let gate = locked(&shared.gate);
    if let Some(stop) = shared.stopped() {
        drop(gate);
        shared.record(seen);
        let message = format!("the run has stopped: {stop}");
        return (Reply::sse(desync_sse(&message)), 0);
    }
    let asked = Asked {
        haystack: &haystack,
        blocks: &open_blocks,
        replied: &replied,
    };
    let claimed = take_turn(shared, actor, &asked);
    if let Err((number, cause)) = &claimed {
        shared.set_stop(actor, *number, cause.clone());
    }
    drop(gate);
    match claimed {
        Ok((number, sse, hold)) => {
            seen.turn = number;
            seen.matched = true;
            shared.record(seen);
            let mut reply = Reply::sse(sse);
            reply.hold = hold;
            (reply, number)
        }
        Err((number, cause)) => {
            let message = format!("turn {number}: {cause}");
            seen.turn = number;
            shared.record(seen);
            (Reply::sse(desync_sse(&message)), 0)
        }
    }
}

/// What a request holds that a turn may need.
struct Asked<'a> {
    /// The last user text.
    haystack: &'a str,
    /// The peer blocks the actor has been shown, in this request or an earlier one.
    blocks: &'a [Block],
    /// The `thread/message` of every ask the model already answered in this request.
    replied: &'a BTreeSet<String>,
}

/// Claim the actor's next turn. The cursor moves only when the turn is served.
fn take_turn(
    shared: &Shared,
    actor: &str,
    asked: &Asked<'_>,
) -> Result<(usize, Vec<u8>, Option<String>), (usize, StopCause)> {
    let Some(script) = shared.scripts.get(actor) else {
        return Err((0, StopCause::NoMoreTurns { scripted: 0 }));
    };
    let mut cursor = locked(&script.cursor);
    let number = *cursor + 1;
    let Some(turn) = script.turns.get(*cursor) else {
        return Err((
            number,
            StopCause::NoMoreTurns {
                scripted: script.turns.len(),
            },
        ));
    };
    let expected = match &turn.expect {
        Operand::Literal(text) => text.clone(),
        Operand::Ref(operand) => match shared.bindings.fact(&operand.reference) {
            None => {
                return Err((
                    number,
                    StopCause::FactUnbound {
                        name: operand.reference.clone(),
                    },
                ));
            }
            Some(value) if value.is_empty() => {
                return Err((
                    number,
                    StopCause::FactEmpty {
                        name: operand.reference.clone(),
                    },
                ));
            }
            Some(value) => value,
        },
    };
    if !asked.haystack.contains(&expected) {
        return Err((number, StopCause::ExpectMissing { expected }));
    }
    let content = bind_content(&turn.content, actor, &shared.bindings, asked)
        .map_err(|cause| (number, cause))?;
    let sse = turn_sse(
        &shared.scene,
        actor,
        number,
        &content,
        turn.stop_reason.as_str(),
        (turn.usage.input_tokens, turn.usage.output_tokens),
    );
    *cursor += 1;
    Ok((number, sse, turn.hold.clone()))
}

/// Fill the two things only the run knows into `converse_with_peer` calls (RR-267-2, -3).
fn bind_content(
    content: &[ContentBlock],
    actor: &str,
    bindings: &Bindings,
    asked: &Asked<'_>,
) -> Result<Vec<ContentBlock>, StopCause> {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolUse { name, input } if name == CONVERSATION_TOOL => {
                Ok(ContentBlock::ToolUse {
                    name: name.clone(),
                    input: bind_conversation_input(input, actor, bindings, asked)?,
                })
            }
            other => Ok(other.clone()),
        })
        .collect()
}

fn bind_conversation_input(
    input: &Value,
    actor: &str,
    bindings: &Bindings,
    asked: &Asked<'_>,
) -> Result<Value, StopCause> {
    let Value::Object(map) = input else {
        return Ok(input.clone());
    };
    let mut map = map.clone();
    let mut alias = None;
    if let Some(Value::String(peer)) = map.get("peer") {
        let bound = bindings
            .alias(actor, peer)
            .ok_or_else(|| StopCause::AliasUnknown { peer: peer.clone() })?;
        map.insert("peer".to_owned(), Value::String(bound.clone()));
        alias = Some(bound);
    }
    if map.get("intent").and_then(Value::as_str) == Some("reply") {
        // An ask is open until a reply of this request names it, and the peer who may be
        // answered is the one the call names: the block's sender is that peer's alias.
        let open: Vec<&Block> = asked
            .blocks
            .iter()
            .filter(|block| block.intent.starts_with("ask to "))
            .filter(|block| !asked.replied.contains(&block.handle()))
            .filter(|block| alias.as_deref().is_some_and(|alias| block.is_from(alias)))
            .collect();
        let [ask] = open.as_slice() else {
            return Err(StopCause::ReplyHandle { open: open.len() });
        };
        map.insert("reply_to".to_owned(), Value::String(ask.handle()));
    }
    Ok(Value::Object(map))
}

// ── Request inspection ───────────────────────────────────────────────────────────────────────

/// Text of the last user-role message, and its tool-result count: its text blocks and its
/// tool results' string contents, which is what "expects text from that result" means.
fn last_user(body: &Value) -> (String, usize) {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return (String::new(), 0);
    };
    for message in messages.iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut tool_results = 0;
        match message.get("content") {
            Some(Value::String(text)) => parts.push(text),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                parts.push(text);
                            }
                        }
                        Some("tool_result") => {
                            tool_results += 1;
                            if let Some(text) = block.get("content").and_then(Value::as_str) {
                                parts.push(text);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        return (parts.join("\n"), tool_results);
    }
    (String::new(), 0)
}

fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

/// Every string of the conversation so far: a block read earlier in the turn is still in the
/// request, and the model may answer it later.
fn history_text(body: &Value) -> String {
    let mut strings = Vec::new();
    if let Some(messages) = body.get("messages") {
        collect_strings(messages, &mut strings);
    }
    strings.join("\n")
}

/// `reply_to` handles of the replies the model already made in this request.
fn replied_handles(body: &Value) -> BTreeSet<String> {
    fn walk(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(handle)) = map.get("reply_to") {
                    out.insert(handle.clone());
                }
                map.values().for_each(|item| walk(item, out));
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    if let Some(messages) = body.get("messages") {
        walk(messages, &mut out);
    }
    out
}

/// A thread or message id in the product's own shape.
fn is_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ID
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An intent field in the product's own words (`DeliveryItem::model_block`).
fn is_intent(text: &str) -> bool {
    matches!(text, "text" | "ask to the agent" | "ask to the operator")
        || text.strip_prefix("reply to ").is_some_and(is_id)
}

/// The handles a conversation tool result named: `thread T message M` pairs, each id in the
/// product's own shape, once each, in order.
fn handed_over(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("Handed over to ") {
        rest = &rest[at + "Handed over to ".len()..];
        let Some(thread_at) = rest.find(": thread ") else {
            break;
        };
        let after = &rest[thread_at + ": thread ".len()..];
        let mut words = after.split_whitespace();
        let (Some(thread), Some("message"), Some(message)) =
            (words.next(), words.next(), words.next())
        else {
            continue;
        };
        let message = message.trim_end_matches('.');
        if is_id(thread) && is_id(message) {
            let handle = format!("{thread}/{message}");
            if !found.contains(&handle) {
                found.push(handle);
            }
        }
    }
    found
}

/// The peer message blocks of `text`, once each. A block is a header the product renders
/// (`DeliveryItem::model_block`) and its own footer. A header whose ids, intent or sender label
/// are not in the product's own shapes is not a block. Text is not kept.
fn peer_blocks(text: &str) -> Vec<Block> {
    let mut found: Vec<Block> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(PEER_OPEN) {
        rest = &rest[at + PEER_OPEN.len()..];
        let Some(close) = rest.find(']') else {
            break;
        };
        let parts: Vec<&str> = rest[..close].split(" | ").collect();
        let [label, thread, message, intent, _mode] = parts.as_slice() else {
            continue;
        };
        let (Some(thread), Some(message)) = (
            thread.strip_prefix("thread "),
            message.strip_prefix("message "),
        ) else {
            continue;
        };
        let printable = |c: char| c.is_ascii_graphic() || c == ' ';
        if !is_id(thread)
            || !is_id(message)
            || !is_intent(intent)
            || label.is_empty()
            || label.len() > MAX_LABEL
            || !label.chars().all(printable)
        {
            continue;
        }
        let footer = format!("[end of peer message {message}]");
        if !rest[close..].contains(&footer) {
            continue;
        }
        let block = Block {
            thread: thread.to_owned(),
            message: message.to_owned(),
            intent: (*intent).to_owned(),
            sender: (*label).to_owned(),
        };
        if !found.contains(&block) {
            found.push(block);
        }
    }
    found
}

// ── SSE (the bytes of `scene_provider.py`) ───────────────────────────────────────────────────

/// Python's `json.dumps` default: every non-ASCII character is written as `\uXXXX`.
fn ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// A JSON string literal, escaped as Python writes it.
fn js(text: &str) -> String {
    ascii(&Value::String(text.to_owned()).to_string())
}

fn event(out: &mut Vec<u8>, kind: &str, data: &str) {
    out.extend_from_slice(format!("event: {kind}\ndata: {data}\n\n").as_bytes());
}

fn turn_sse(
    scene: &str,
    actor: &str,
    number: usize,
    content: &[ContentBlock],
    stop_reason: &str,
    (input_tokens, output_tokens): (u32, u32),
) -> Vec<u8> {
    let mut out = Vec::new();
    event(
        &mut out,
        "message_start",
        &format!(
            r#"{{"type":"message_start","message":{{"usage":{{"input_tokens":{input_tokens}}}}}}}"#
        ),
    );
    for (index, block) in content.iter().enumerate() {
        match block {
            ContentBlock::Text { text } => {
                event(
                    &mut out,
                    "content_block_start",
                    &format!(
                        r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"text","text":""}}}}"#
                    ),
                );
                event(
                    &mut out,
                    "content_block_delta",
                    &format!(
                        r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"text_delta","text":{}}}}}"#,
                        js(text)
                    ),
                );
            }
            ContentBlock::ToolUse { name, input } => {
                let id = format!("toolu_{scene}_{actor}_{number}_{index}");
                event(
                    &mut out,
                    "content_block_start",
                    &format!(
                        r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"tool_use","id":{},"name":{}}}}}"#,
                        js(&id),
                        js(name)
                    ),
                );
                // Two fragments, as the adapter's fixture has them: tool input is assembled
                // from `partial_json` and parsed at `content_block_stop`.
                let payload = ascii(&input.to_string());
                let cut = (payload.len() / 2).max(1).min(payload.len());
                for fragment in [&payload[..cut], &payload[cut..]] {
                    event(
                        &mut out,
                        "content_block_delta",
                        &format!(
                            r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"input_json_delta","partial_json":{}}}}}"#,
                            js(fragment)
                        ),
                    );
                }
            }
        }
        event(
            &mut out,
            "content_block_stop",
            &format!(r#"{{"type":"content_block_stop","index":{index}}}"#),
        );
    }
    event(
        &mut out,
        "message_delta",
        &format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":{}}},"usage":{{"output_tokens":{output_tokens}}}}}"#,
            js(stop_reason)
        ),
    );
    event(&mut out, "message_stop", r#"{"type":"message_stop"}"#);
    out
}

fn desync_sse(reason: &str) -> Vec<u8> {
    let mut out = Vec::new();
    event(
        &mut out,
        "error",
        &format!(
            r#"{{"type":"error","error":{{"type":"scene_desync","message":{}}}}}"#,
            js(reason)
        ),
    );
    out
}

fn title_sse() -> Vec<u8> {
    let mut out = Vec::new();
    event(
        &mut out,
        "message_start",
        r#"{"type":"message_start","message":{"usage":{"input_tokens":0}}}"#,
    );
    event(
        &mut out,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    );
    event(
        &mut out,
        "content_block_delta",
        &format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{}}}}}"#,
            js(TITLE_TEXT)
        ),
    );
    event(
        &mut out,
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    );
    event(
        &mut out,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
    );
    event(&mut out, "message_stop", r#"{"type":"message_stop"}"#);
    out
}

#[cfg(test)]
mod tests {
    use super::handed_over;

    #[test]
    fn a_handed_over_tool_result_names_the_ask_by_its_ids_and_nothing_else_does() {
        let text = "Handed over to agent-1a2b3c4d: thread th-1 message m_7. This is not \
                    delivery; queued, held, admitted and answered arrive later as receipts.";
        assert_eq!(handed_over(text), ["th-1/m_7"]);
        // The same ask twice in one request is one handle; two asks are two, in order.
        let two = format!("{text}\n{text}\nHanded over to agent-1a2b3c4d: thread th-2 message m8.");
        assert_eq!(handed_over(&two), ["th-1/m_7", "th-2/m8"]);
        // A peer's own words that imitate it are not a handle: ids are in the product's shape.
        assert!(handed_over("Handed over to x: thread a/b message c.").is_empty());
        assert!(handed_over("thread th-1 message m_7").is_empty());
        assert!(handed_over("Handed over to x: thread only").is_empty());
    }
}
