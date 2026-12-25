//! The scripted provider of a try-it run: the Anthropic Messages stream, on loopback.
//!
//! One listener per actor, each bound to `127.0.0.1:0`. Every actor of a run points its
//! `ANTHROPIC_BASE_URL` at its own listener, so which actor is asking is the port, never a
//! credential, and no request is ever matched to a script by anything but the actor that
//! made it. The number of actors is the number of scripts: two for the control-centre pack,
//! three or four for a room, with no assumption about pairs.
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

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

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
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// How long one connection may take to deliver its request.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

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
pub struct Bindings(Arc<Mutex<BindingTable>>);

#[derive(Debug, Default)]
struct BindingTable {
    facts: BTreeMap<String, String>,
    aliases: BTreeMap<(String, String), String>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Bindings {
    /// Bind the actual tool result a scene's `fact` step captured. A name bound again takes
    /// the new value (a later scene may reuse a name).
    pub fn bind_fact(&self, name: &str, value: &str) {
        locked(&self.0)
            .facts
            .insert(name.to_owned(), value.to_owned());
    }

    /// Bind `alias` as the name `speaker`'s roster gives the actor `peer`.
    pub fn bind_alias(&self, speaker: &str, peer: &str, alias: &str) {
        locked(&self.0)
            .aliases
            .insert((speaker.to_owned(), peer.to_owned()), alias.to_owned());
    }

    fn fact(&self, name: &str) -> Option<String> {
        locked(&self.0).facts.get(name).cloned()
    }

    fn alias(&self, speaker: &str, peer: &str) -> Option<String> {
        locked(&self.0)
            .aliases
            .get(&(speaker.to_owned(), peer.to_owned()))
            .cloned()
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
    #[error("the listener failed: {0:?}")]
    Listener(io::ErrorKind),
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
    ledger: Mutex<Vec<Seen>>,
}

impl Shared {
    fn stopped(&self) -> Option<Stop> {
        self.stop.borrow().clone()
    }

    /// The first stop wins; later ones are only requests answered with it.
    fn stop_run(&self, actor: &str, turn: usize, cause: StopCause) {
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

    fn record(&self, mut seen: Seen) {
        let mut ledger = locked(&self.ledger);
        seen.n = ledger.iter().filter(|s| s.actor == seen.actor).count() + 1;
        ledger.push(seen);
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
        let shared = Arc::new(Shared {
            scene: scene.to_owned(),
            scripts: table,
            bindings: Bindings::default(),
            stop,
            ledger: Mutex::new(Vec::new()),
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

    /// Why the run stopped, if it did.
    #[must_use]
    pub fn stop(&self) -> Option<Stop> {
        self.shared.stopped()
    }

    /// A signal that changes to `Some` when the run stops, for the runner to wait on.
    #[must_use]
    pub fn stop_signal(&self) -> watch::Receiver<Option<Stop>> {
        self.stopped.clone()
    }

    /// Every request so far, in the order they were answered.
    #[must_use]
    pub fn seen(&self) -> Vec<Seen> {
        locked(&self.shared.ledger).clone()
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
}

impl Reply {
    fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.as_bytes().to_vec(),
        }
    }

    fn sse(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body,
        }
    }
}

const fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    }
}

async fn serve_connection(mut stream: TcpStream, shared: Arc<Shared>, actor: String) {
    let read = tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream))
        .await
        .unwrap_or(Read::Closed);
    let (reply, delivered_turn) = match read {
        Read::Closed => return,
        Read::Malformed => {
            shared.stop_run(&actor, 0, StopCause::UnreadableBody);
            shared.record(unexpected(&actor));
            (Reply::json(400, r#"{"error":"unparseable body"}"#), 0)
        }
        Read::Request(request) => answer(&shared, &actor, &request),
    };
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
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Read::Malformed;
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Read::Malformed;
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
            (Reply::json(200, r#"{"data":[],"has_more":false}"#), 0)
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
                    method: method.to_owned(),
                    path: path.to_owned(),
                },
            );
            shared.record(unexpected(actor));
            (Reply::json(404, r#"{"error":"unknown path"}"#), 0)
        }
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
    let mut seen = Seen {
        tool_results,
        peer_blocks: blocks.clone(),
        ..unexpected(actor)
    };
    seen.kind = RequestKind::Turn;

    // A run that has stopped serves nothing more: no turn is consumed and none is made up.
    if let Some(stop) = shared.stopped() {
        shared.record(seen);
        let message = format!("the run has stopped: {stop}");
        return (Reply::sse(desync_sse(&message)), 0);
    }
    match take_turn(shared, actor, &haystack, &blocks) {
        Ok((number, sse)) => {
            seen.turn = number;
            seen.matched = true;
            shared.record(seen);
            (Reply::sse(sse), number)
        }
        Err((number, cause)) => {
            let message = format!("turn {number}: {cause}");
            shared.stop_run(actor, number, cause);
            seen.turn = number;
            shared.record(seen);
            (Reply::sse(desync_sse(&message)), 0)
        }
    }
}

/// Claim the actor's next turn. The cursor moves only when the turn is served.
fn take_turn(
    shared: &Shared,
    actor: &str,
    haystack: &str,
    blocks: &[PeerBlockRef],
) -> Result<(usize, Vec<u8>), (usize, StopCause)> {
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
    if !haystack.contains(&expected) {
        return Err((number, StopCause::ExpectMissing { expected }));
    }
    let content = bind_content(&turn.content, actor, &shared.bindings, blocks)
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
    Ok((number, sse))
}

/// Fill the two things only the run knows into `converse_with_peer` calls (RR-267-2, -3).
fn bind_content(
    content: &[ContentBlock],
    actor: &str,
    bindings: &Bindings,
    blocks: &[PeerBlockRef],
) -> Result<Vec<ContentBlock>, StopCause> {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolUse { name, input } if name == CONVERSATION_TOOL => {
                Ok(ContentBlock::ToolUse {
                    name: name.clone(),
                    input: bind_conversation_input(input, actor, bindings, blocks)?,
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
    blocks: &[PeerBlockRef],
) -> Result<Value, StopCause> {
    let Value::Object(map) = input else {
        return Ok(input.clone());
    };
    let mut map = map.clone();
    if let Some(Value::String(peer)) = map.get("peer") {
        let alias = bindings
            .alias(actor, peer)
            .ok_or_else(|| StopCause::AliasUnknown { peer: peer.clone() })?;
        map.insert("peer".to_owned(), Value::String(alias));
    }
    if map.get("intent").and_then(Value::as_str) == Some("reply") {
        let asks: Vec<&PeerBlockRef> = blocks
            .iter()
            .filter(|block| block.intent.starts_with("ask to "))
            .collect();
        let [ask] = asks.as_slice() else {
            return Err(StopCause::ReplyHandle { open: asks.len() });
        };
        map.insert(
            "reply_to".to_owned(),
            Value::String(format!("{}/{}", ask.thread, ask.message)),
        );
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

/// The peer message blocks of `text`, once each. A block is a header the product renders
/// (`DeliveryItem::model_block`) and its own footer; ids and intent are read, text is not kept.
fn peer_blocks(text: &str) -> Vec<PeerBlockRef> {
    let mut found: Vec<PeerBlockRef> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(PEER_OPEN) {
        rest = &rest[at + PEER_OPEN.len()..];
        let Some(close) = rest.find(']') else {
            break;
        };
        let parts: Vec<&str> = rest[..close].split(" | ").collect();
        let [_label, thread, message, intent, _mode] = parts.as_slice() else {
            continue;
        };
        let (Some(thread), Some(message)) = (
            thread.strip_prefix("thread "),
            message.strip_prefix("message "),
        ) else {
            continue;
        };
        let footer = format!("[end of peer message {message}]");
        if !rest[close..].contains(&footer) {
            continue;
        }
        let block = PeerBlockRef {
            thread: thread.to_owned(),
            message: message.to_owned(),
            intent: (*intent).to_owned(),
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
