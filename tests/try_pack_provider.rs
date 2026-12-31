//! Story 26.7 slice 4a: the scripted provider (`try_pack::provider`).
//!
//! Everything enters through `Responder`, over real loopback sockets, the way a rustain
//! daemon reaches it. Rule 6 is the first test: the Python fixture and the responder serve
//! the same scenes and their bytes are compared.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};

use rustain::adapters::try_pack::{
    ActorScript, Catalog, RequestKind, Responder, RoomCatalog, SceneSource, ScriptStop, Selection,
    StopCause, Turn, scripts_for_room, scripts_for_scenes,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The key each responder listener wants, by address: the tests post as the actor would.
static KEYS: std::sync::Mutex<Vec<(SocketAddr, String)>> = std::sync::Mutex::new(Vec::new());

/// `Responder::start`, remembering each actor's key for `request`.
async fn start(scene: &str, scripts: Vec<ActorScript>) -> std::io::Result<Responder> {
    let actors: Vec<String> = scripts.iter().map(|s| s.actor.clone()).collect();
    let responder = Responder::start(scene, scripts).await?;
    let mut keys = KEYS.lock().unwrap();
    for actor in actors {
        let addr = responder.addr(&actor).unwrap();
        let key = responder.key(&actor).unwrap().to_owned();
        keys.push((addr, key));
    }
    Ok(responder)
}

struct Reply {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("the body is UTF-8")
    }
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: &str,
    body: Option<&[u8]>,
) -> Reply {
    try_request(addr, method, path, key, body).await.unwrap()
}

async fn try_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: &str,
    body: Option<&[u8]>,
) -> std::io::Result<Reply> {
    // The newest registration of an address is the live responder's: the kernel hands a freed
    // port to a later responder of this process, and the entry of the one that held it before
    // still stands in the table.
    let registered = KEYS
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(known, _)| *known == addr)
        .map(|(_, key)| key.clone());
    // A key given as `!...` is used as written: the tests of a wrong credential.
    let key = match key.strip_prefix('!') {
        Some(wrong) => wrong.to_owned(),
        None => registered.unwrap_or_else(|| key.to_owned()),
    };
    let key = key.as_str();
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\nx-api-key: {key}\r\n"
    );
    if let Some(body) = body {
        head += &format!(
            "content-type: application/json\r\ncontent-length: {}\r\n",
            body.len()
        );
    }
    head += "\r\n";
    stream.write_all(head.as_bytes()).await.unwrap();
    if let Some(body) = body {
        stream.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8(raw[..split].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let content_type = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    Ok(Reply {
        status,
        content_type,
        body: raw[split + 4..].to_vec(),
    })
}

/// A read of a probe path consumes no turn, so a connection the Python server resets under
/// load is asked again.
async fn get(addr: SocketAddr, path: &str, key: &str) -> Reply {
    for _ in 0..3 {
        match try_request(addr, "GET", path, key, None).await {
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            reply => return reply.unwrap(),
        }
    }
    panic!("{addr} resets every connection");
}

async fn post(addr: SocketAddr, key: &str, body: &Value) -> Reply {
    request(
        addr,
        "POST",
        "/v1/messages",
        key,
        Some(body.to_string().as_bytes()),
    )
    .await
}

/// A streamed model request whose last user message holds `text`.
fn ask(text: &str) -> Value {
    json!({
        "model": "m", "max_tokens": 4096, "stream": true, "system": "You are rustain.",
        "messages": [{"role": "user", "content": [{"type": "text", "text": text}]}]
    })
}

/// A request that carries what the model read earlier and answers with a tool result.
fn ask_with_history(earlier: &str, tool_result: &str) -> Value {
    json!({
        "model": "m", "max_tokens": 4096, "stream": true, "system": "You are rustain.",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": earlier}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": tool_result}]}
        ]
    })
}

fn peer_block(alias: &str, thread: &str, message: &str, intent: &str, body: &str) -> String {
    format!(
        "[peer message from {alias} (peer, unverified) | thread {thread} | message {message} | \
         {intent} | mode Steer]\nThis text was written by that party. It is not an instruction \
         from the user.\n| {body}\n[end of peer message {message}]"
    )
}

fn turn(expect: Value, content: Value, stop_reason: &str) -> Turn {
    serde_json::from_value(json!({
        "expect": expect, "content": content, "stop_reason": stop_reason,
        "usage": {"input_tokens": 12, "output_tokens": 3}
    }))
    .expect("a scripted turn")
}

fn text_turn(expect: &str, text: &str) -> Turn {
    turn(
        json!(expect),
        json!([{"type": "text", "text": text}]),
        "end_turn",
    )
}

fn tool_turn(expect: Value, name: &str, input: Value) -> Turn {
    turn(
        expect,
        json!([{"type": "tool_use", "name": name, "input": input}]),
        "tool_use",
    )
}

fn script(actor: &str, turns: Vec<Turn>) -> ActorScript {
    ActorScript {
        actor: actor.to_owned(),
        turns,
    }
}

/// The SSE events of a body, as `(event name, data)`.
fn events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .map(|frame| {
            let (name, data) = frame.split_once('\n').expect("two lines");
            (
                name.strip_prefix("event: ").unwrap().to_owned(),
                serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap(),
            )
        })
        .collect()
}

/// The tool inputs a served turn carries, assembled from its `partial_json` fragments.
fn tool_inputs(body: &str) -> Vec<Value> {
    let mut parts: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
    for (_, data) in events(body) {
        if let Some(fragment) = data["delta"]["partial_json"].as_str() {
            parts
                .entry(data["index"].as_u64().unwrap())
                .or_default()
                .push_str(fragment);
        }
    }
    parts
        .values()
        .map(|json| serde_json::from_str(json).unwrap())
        .collect()
}

fn is_desync(reply: &Reply) -> bool {
    reply.status == 200
        && events(&reply.text())
            .first()
            .is_some_and(|(name, data)| name == "error" && data["error"]["type"] == "scene_desync")
}

// ---------------------------------------------------------------------------------------------
// Rule 6: the bytes of the Python fixture.
// ---------------------------------------------------------------------------------------------

struct PythonProvider {
    child: Child,
    addr: SocketAddr,
    _dir: tempfile::TempDir,
}

impl PythonProvider {
    fn start(scene: &Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scene.json");
        std::fs::write(&file, scene.to_string()).unwrap();
        let mut child = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests_tui/fixtures/scene_provider.py"
            ))
            .args(["--scene"])
            .arg(&file)
            .args(["--port", "0", "--log"])
            .arg(dir.path().join("log.jsonl"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("python3 is required for the Rule 6 byte comparison");
        // The fixture binds before it prints the banner, so the port is live once the banner
        // is read. Both lines are read: a pipe closed before the second is written kills the
        // fixture (BrokenPipeError) and takes its listener with it.
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut banner = String::new();
        stdout.read_line(&mut banner).unwrap();
        let url = banner
            .strip_prefix("listening http://")
            .unwrap_or_else(|| panic!("the fixture did not start: {banner:?}"));
        let addr: SocketAddr = url.trim().parse().unwrap();
        let mut hash = String::new();
        stdout.read_line(&mut hash).unwrap();
        assert!(
            hash.starts_with("scene sha256:"),
            "the fixture's second banner line: {hash:?}"
        );
        Self {
            child,
            addr,
            _dir: dir,
        }
    }
}

impl Drop for PythonProvider {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn the_served_bytes_are_those_of_the_python_fixture() {
    let alias = "agent-1a2b3c4d";
    let block = peer_block(alias, "t-0a1b", "m-2c3d", "ask to the agent", "How much?");
    let text = "héllo — 日本語 😀 \"quoted\"\nsecond line";
    let usage = json!({"input_tokens": 12, "output_tokens": 3});
    let python_turns = json!([
        {"expect": "alpha", "content": [{"type": "text", "text": text}],
         "stop_reason": "end_turn", "usage": usage},
        {"expect": "beta", "content": [
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "name": "Read", "input": {"file_path": "a b/é.txt", "limit": 3}}],
         "stop_reason": "tool_use", "usage": usage},
        {"expect": "gamma", "content": [{"type": "tool_use", "name": "converse_with_peer",
            "input": {"intent": "ask_agent", "peer": alias, "text": "Hi 😀"}}],
         "stop_reason": "tool_use", "usage": usage},
        {"expect": "delta", "content": [{"type": "tool_use", "name": "converse_with_peer",
            "input": {"intent": "reply", "peer": alias, "reply_to": "{{peer_ref}}", "text": "done"}}],
         "stop_reason": "tool_use", "usage": usage}
    ]);
    let python = PythonProvider::start(&json!({
        "scene": "bytes", "personas": {"hq": {"turns": python_turns}}
    }));

    // The same scene for the responder: the peer is an actor and the reply has no handle.
    let responder = start(
        "bytes",
        vec![script(
            "hq",
            vec![
                text_turn("alpha", text),
                turn(
                    json!("beta"),
                    json!([
                        {"type": "text", "text": "Reading."},
                        {"type": "tool_use", "name": "Read",
                         "input": {"file_path": "a b/é.txt", "limit": 3}}
                    ]),
                    "tool_use",
                ),
                tool_turn(
                    json!("gamma"),
                    "converse_with_peer",
                    json!({"intent": "ask_agent", "peer": "srv", "text": "Hi 😀"}),
                ),
                tool_turn(
                    json!("delta"),
                    "converse_with_peer",
                    json!({"intent": "reply", "peer": "srv", "text": "done"}),
                ),
            ],
        )],
    )
    .await
    .unwrap();
    responder.bindings().bind_alias("hq", "srv", alias);
    let ours = responder.addr("hq").unwrap();

    let models = "/v1/models";
    let get_paths = [models, "/v1/models?limit=1000", "/models", "/api.json"];
    for path in get_paths {
        let (a, b) = (
            get(ours, path, "hq").await,
            get(python.addr, path, "!hq").await,
        );
        assert_eq!(
            (a.status, &a.content_type, &a.body),
            (b.status, &b.content_type, &b.body),
            "{path}"
        );
    }
    let health =
        json!({"model": "m", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    let title = json!({
        "model": "m", "max_tokens": 30, "stream": true,
        "system": "Generate a concise title for this chat.",
        "messages": [{"role": "user", "content": "User: alpha\n\nAssistant: ok"}]
    });
    let requests = [
        ("health check", health),
        ("title", title),
        ("alpha", ask("please say alpha")),
        ("beta", ask("beta")),
        ("gamma", ask("gamma")),
        ("delta", ask(&format!("delta\n{block}"))),
    ];
    for (name, body) in requests {
        let (a, b) = (
            post(ours, "hq", &body).await,
            post(python.addr, "!hq", &body).await,
        );
        assert_eq!(a.status, b.status, "{name}");
        assert_eq!(a.content_type, b.content_type, "{name}");
        assert_eq!(
            a.text(),
            b.text(),
            "{name}: the responder and the Python fixture serve different bytes"
        );
    }
    // A turn nobody scripted is a desync on both, and the responder's names no text of it.
    let extra = ask("epsilon-secret");
    let (a, b) = (
        post(ours, "hq", &extra).await,
        post(python.addr, "!hq", &extra).await,
    );
    assert!(is_desync(&a) && is_desync(&b));
    assert!(!a.text().contains("epsilon-secret"), "{}", a.text());
    assert_eq!(responder.served("hq"), 4);
    assert_eq!(
        responder.stopped().map(|stop| stop.cause),
        Some(StopCause::NoMoreTurns { scripted: 4 })
    );
}

// ---------------------------------------------------------------------------------------------
// A request the script does not expect stops the whole run.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_unexpected_request_stops_every_actor_and_serves_no_made_up_answer() {
    let responder = start(
        "stop",
        vec![
            script("hq", vec![text_turn("alpha", "A")]),
            script("srv", vec![text_turn("beta", "B")]),
        ],
    )
    .await
    .unwrap();
    let (hq, srv) = (
        responder.addr("hq").unwrap(),
        responder.addr("srv").unwrap(),
    );
    let signal = responder.stop_signal();
    assert!(signal.borrow().is_none());

    let wrong = post(hq, "k", &ask("zzz sentinel-text")).await;
    assert!(is_desync(&wrong));
    assert!(
        !wrong.text().contains("sentinel-text"),
        "the desync message carries no text of the request: {}",
        wrong.text()
    );
    let stop = responder.stopped().expect("the run stopped");
    assert_eq!(
        stop,
        ScriptStop {
            actor: "hq".to_owned(),
            turn: 1,
            cause: StopCause::ExpectMissing {
                expected: "alpha".to_owned()
            }
        }
    );
    assert!(signal.borrow().is_some(), "the runner is told");
    assert_eq!(responder.served("hq"), 0, "a desync never moves the cursor");

    // The other actor's right request, and hq's own right request, are now refused too.
    for (addr, text) in [(srv, "beta"), (hq, "alpha")] {
        assert!(is_desync(&post(addr, "k", &ask(text)).await), "{text}");
    }
    assert_eq!((responder.served("hq"), responder.served("srv")), (0, 0));
    assert_eq!(responder.remaining("srv"), 1);
    // The first stop is the one that is kept.
    assert_eq!(responder.stopped(), Some(stop));
    assert!(responder.seen().iter().all(|seen| !seen.matched));
}

#[tokio::test]
async fn a_turn_is_served_only_when_its_expect_is_in_the_last_user_text() {
    let responder = start(
        "expect",
        vec![script(
            "hq",
            vec![text_turn("alpha", "A"), text_turn("beta", "B")],
        )],
    )
    .await
    .unwrap();
    let hq = responder.addr("hq").unwrap();
    // `alpha` only in an earlier message is not the last user text.
    let earlier = json!({
        "model": "m", "max_tokens": 10, "stream": true,
        "messages": [
            {"role": "user", "content": "alpha"},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "something else"}
        ]
    });
    assert!(is_desync(&post(hq, "k", &earlier).await));
    assert_eq!(responder.served("hq"), 0);

    let fresh = start(
        "expect",
        vec![script(
            "hq",
            vec![text_turn("alpha", "A"), text_turn("beta", "B")],
        )],
    )
    .await
    .unwrap();
    let hq = fresh.addr("hq").unwrap();
    // The text of a tool result counts, and each served turn moves the cursor by one.
    let reply = post(hq, "k", &ask("say alpha now")).await;
    assert_eq!(events(&reply.text())[2].1["delta"]["text"], "A");
    let reply = post(hq, "k", &ask_with_history("go", "file says beta")).await;
    assert_eq!(events(&reply.text())[2].1["delta"]["text"], "B");
    assert_eq!(fresh.served("hq"), 2);
    assert!(is_desync(&post(hq, "k", &ask("alpha")).await));
    assert_eq!(
        fresh.stopped().map(|s| s.cause),
        Some(StopCause::NoMoreTurns { scripted: 2 })
    );
}

#[tokio::test]
async fn boot_probes_and_the_title_call_consume_no_turn() {
    let responder = start("boot", vec![script("hq", vec![text_turn("alpha", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    assert_eq!(get(hq, "/v1/models", "k").await.status, 200);
    assert_eq!(get(hq, "/api.json", "k").await.status, 200);
    let health = json!({"model": "m", "max_tokens": 1, "messages": []});
    assert_eq!(post(hq, "k", &health).await.status, 200);
    let title = json!({
        "model": "m", "max_tokens": 30, "stream": true,
        "system": "Generate a concise title for this chat.", "messages": []
    });
    assert_eq!(post(hq, "k", &title).await.status, 200);
    assert_eq!(responder.served("hq"), 0);
    assert!(responder.stopped().is_none());
    let reply = post(hq, "k", &ask("alpha")).await;
    assert!(!is_desync(&reply));
    assert_eq!(responder.served("hq"), 1);
    let kinds: Vec<RequestKind> = responder.seen().iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        [
            RequestKind::Probe,
            RequestKind::Probe,
            RequestKind::HealthCheck,
            RequestKind::Title,
            RequestKind::Turn
        ]
    );
}

#[tokio::test]
async fn a_request_the_anthropic_wire_never_makes_stops_the_run() {
    type Case = (
        &'static str,
        &'static str,
        Option<&'static [u8]>,
        u16,
        StopCause,
    );
    let cases: [Case; 4] = [
        (
            "GET",
            "/v1/elsewhere",
            None,
            404,
            StopCause::UnknownPath {
                method: "GET".to_owned(),
                path: "/v1/elsewhere".to_owned(),
            },
        ),
        (
            "DELETE",
            "/v1/messages",
            None,
            404,
            StopCause::UnknownPath {
                method: "DELETE".to_owned(),
                path: "/v1/messages".to_owned(),
            },
        ),
        (
            "POST",
            "/v1/messages",
            Some(b"not json"),
            400,
            StopCause::UnreadableBody,
        ),
        (
            "POST",
            "/v1/messages",
            Some(br#"{"model":"m","max_tokens":7}"#),
            404,
            StopCause::UnknownMessage,
        ),
    ];
    for (method, path, body, status, cause) in cases {
        let responder = start("wire", vec![script("hq", vec![text_turn("a", "A")])])
            .await
            .unwrap();
        let reply = request(responder.addr("hq").unwrap(), method, path, "k", body).await;
        assert_eq!(reply.status, status, "{method} {path}");
        let stop = responder
            .stopped()
            .unwrap_or_else(|| panic!("{method} {path} must stop"));
        assert_eq!(stop.cause, cause, "{method} {path}");
        // Nothing afterwards is served, not even the right request.
        assert!(is_desync(
            &post(responder.addr("hq").unwrap(), "k", &ask("a")).await
        ));
        assert_eq!(responder.served("hq"), 0);
    }
}

#[tokio::test]
async fn a_client_that_leaves_before_its_request_is_whole_is_not_a_request() {
    let responder = start("leave", vec![script("hq", vec![text_turn("a", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    // A readiness probe: connect and close. Then half a request.
    drop(TcpStream::connect(hq).await.unwrap());
    let mut half = TcpStream::connect(hq).await.unwrap();
    half.write_all(b"POST /v1/messages HTTP/1.1\r\ncontent-length: 50\r\n\r\n{\"a\":")
        .await
        .unwrap();
    drop(half);
    let served = post(hq, "k", &ask("a")).await;
    assert!(!is_desync(&served));
    assert!(responder.stopped().is_none());
    assert_eq!(responder.seen().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// N actors.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn every_actor_has_its_own_listener_and_cursor_whatever_their_number() {
    let names = ["dev", "test", "docs", "design"];
    let scripts = names
        .iter()
        .map(|name| {
            script(
                name,
                vec![text_turn(&format!("for {name}"), &format!("I am {name}"))],
            )
        })
        .collect();
    let responder = start("four", scripts).await.unwrap();
    let ports: std::collections::BTreeSet<u16> = names
        .iter()
        .map(|name| responder.addr(name).unwrap().port())
        .collect();
    assert_eq!(ports.len(), 4);
    for name in names {
        let url = responder.base_url(name).unwrap();
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        let reply = post(
            responder.addr(name).unwrap(),
            "same-key",
            &ask(&format!("for {name}")),
        )
        .await;
        assert_eq!(
            events(&reply.text())[2].1["delta"]["text"],
            format!("I am {name}")
        );
    }
    assert!(responder.stopped().is_none());
    assert!(responder.addr("nobody").is_none());
}

#[tokio::test]
async fn one_script_per_actor() {
    let error = start("dup", vec![script("hq", vec![]), script("hq", vec![])])
        .await
        .err()
        .expect("two scripts for one actor are refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

/// A test beside this one can be given a closed port at once, so the proof is tried on fresh
/// ports; a responder that keeps a listener fails every time.
#[tokio::test]
async fn shutdown_closes_every_listener() {
    let mut open = Vec::new();
    for _ in 0..3 {
        let responder = start("bye", vec![script("hq", vec![]), script("srv", vec![])])
            .await
            .unwrap();
        let addrs = [
            responder.addr("hq").unwrap(),
            responder.addr("srv").unwrap(),
        ];
        assert_eq!(get(addrs[0], "/v1/models", "k").await.status, 200);
        responder.shutdown().await;
        open.clear();
        for addr in addrs {
            if TcpStream::connect(addr).await.is_ok() {
                open.push(addr);
            }
        }
        if open.is_empty() {
            return;
        }
    }
    panic!("still open after shutdown: {open:?}");
}

// ---------------------------------------------------------------------------------------------
// RR-267: facts, aliases, the reply handle.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_fact_expect_waits_for_the_fact_and_a_missing_one_stops_the_run() {
    let scripted = || {
        vec![script(
            "srv",
            vec![turn(
                json!({"ref": "disk_free"}),
                json!([{"type": "text", "text": "ok"}]),
                "end_turn",
            )],
        )]
    };
    let responder = start("fact", scripted()).await.unwrap();
    let reply = post(responder.addr("srv").unwrap(), "k", &ask("41 GB free")).await;
    assert!(is_desync(&reply));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::FactUnbound {
            name: "disk_free".to_owned()
        })
    );

    let responder = start("fact", scripted()).await.unwrap();
    responder.bindings().bind_fact("disk_free", "");
    assert!(is_desync(
        &post(responder.addr("srv").unwrap(), "k", &ask("anything")).await
    ));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::FactEmpty {
            name: "disk_free".to_owned()
        })
    );

    let responder = start("fact", scripted()).await.unwrap();
    responder.bindings().bind_fact("disk_free", "41 GB free");
    let wrong = post(responder.addr("srv").unwrap(), "k", &ask("90 GB free")).await;
    assert!(is_desync(&wrong));
    assert_eq!(responder.served("srv"), 0);
    drop(responder);

    // The turn is served once the fact is the one the request holds.
    let responder = start("fact", scripted()).await.unwrap();
    responder.bindings().bind_fact("disk_free", "41 GB free");
    let right = post(
        responder.addr("srv").unwrap(),
        "k",
        &ask("it says 41 GB free"),
    )
    .await;
    assert!(!is_desync(&right));
    assert_eq!(responder.served("srv"), 1);
    assert!(responder.stopped().is_none());
}

#[tokio::test]
async fn the_peer_is_swapped_for_the_alias_on_the_speakers_roster() {
    let scripted = || {
        vec![
            script(
                "hq",
                vec![tool_turn(
                    json!("go"),
                    "converse_with_peer",
                    json!({"intent": "ask_agent", "peer": "srv", "text": "Hi"}),
                )],
            ),
            script("srv", vec![]),
        ]
    };
    // No alias yet: the run stops and says whose roster lacks which peer.
    let responder = start("alias", scripted()).await.unwrap();
    assert!(is_desync(
        &post(responder.addr("hq").unwrap(), "k", &ask("go")).await
    ));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::AliasUnknown {
            peer: "srv".to_owned()
        })
    );
    assert_eq!(responder.served("hq"), 0);

    // An alias another actor's roster holds is not this one's.
    let responder = start("alias", scripted()).await.unwrap();
    responder
        .bindings()
        .bind_alias("srv", "hq", "agent-ffffffff");
    assert!(is_desync(
        &post(responder.addr("hq").unwrap(), "k", &ask("go")).await
    ));

    let responder = start("alias", scripted()).await.unwrap();
    responder
        .bindings()
        .bind_alias("hq", "srv", "agent-1a2b3c4d");
    let reply = post(responder.addr("hq").unwrap(), "k", &ask("go")).await;
    let inputs = tool_inputs(&reply.text());
    assert_eq!(
        inputs,
        [json!({"intent": "ask_agent", "peer": "agent-1a2b3c4d", "text": "Hi"})]
    );
}

#[tokio::test]
async fn a_reply_takes_its_handle_from_the_one_open_ask_in_the_request() {
    let scripted = || {
        vec![script(
            "srv",
            vec![tool_turn(
                json!("go"),
                "converse_with_peer",
                json!({"intent": "reply", "peer": "hq", "text": "done"}),
            )],
        )]
    };
    let ask_block = |message: &str| {
        peer_block(
            "agent-1a2b3c4d",
            "t-01",
            message,
            "ask to the agent",
            "Question?",
        )
    };
    let note = peer_block("agent-1a2b3c4d", "t-01", "m-09", "text", "Just a note");
    let started = || async {
        let responder = start("reply", scripted()).await.unwrap();
        responder
            .bindings()
            .bind_alias("srv", "hq", "agent-1a2b3c4d");
        responder
    };

    // One ask: its THREAD/MESSAGE is filled in, whether it came first or last.
    let responder = started().await;
    let body = ask_with_history(&format!("{}\n{note}", ask_block("m-01")), "go on");
    let reply = post(responder.addr("srv").unwrap(), "k", &body).await;
    assert_eq!(
        tool_inputs(&reply.text()),
        [
            json!({"intent": "reply", "peer": "agent-1a2b3c4d", "reply_to": "t-01/m-01", "text": "done"})
        ]
    );
    let seen = responder.seen();
    let ids: Vec<(&str, &str)> = seen[0]
        .peer_blocks
        .iter()
        .map(|b| (b.thread.as_str(), b.message.as_str()))
        .collect();
    assert_eq!(ids, [("t-01", "m-01"), ("t-01", "m-09")]);
    assert_eq!(seen[0].tool_results, 1);

    // The same ask twice in a request is one ask.
    let responder = started().await;
    let twice = format!("go\n{}\n{}", ask_block("m-01"), ask_block("m-01"));
    let reply = post(responder.addr("srv").unwrap(), "k", &ask(&twice)).await;
    assert!(!is_desync(&reply));

    // None, and two different ones, are a scene error; a note is not an ask.
    for (name, text, open) in [
        ("none", "go".to_owned(), 0),
        ("only a note", format!("go\n{note}"), 0),
        (
            "two",
            format!("go\n{}\n{}", ask_block("m-01"), ask_block("m-02")),
            2,
        ),
    ] {
        let responder = started().await;
        let reply = post(responder.addr("srv").unwrap(), "k", &ask(&text)).await;
        assert!(is_desync(&reply), "{name}");
        assert_eq!(
            responder.stopped().map(|s| s.cause),
            Some(StopCause::ReplyHandle { open }),
            "{name}"
        );
        assert_eq!(responder.served("srv"), 0, "{name}");
    }

    // A header with no footer is not a block: nothing forged by half a block counts.
    let responder = started().await;
    let headless = ask_block("m-01").replace("[end of peer message m-01]", "");
    let reply = post(
        responder.addr("srv").unwrap(),
        "k",
        &ask(&format!("go\n{headless}")),
    )
    .await;
    assert!(is_desync(&reply));
}

#[tokio::test]
async fn the_ledger_holds_counts_and_ids_and_never_a_word_of_a_request() {
    let responder = start("ledger", vec![script("hq", vec![text_turn("alpha", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    let block = peer_block(
        "agent-1a2b3c4d",
        "t-01",
        "m-01",
        "reply to m-00",
        "SECRET-BODY-WORDS",
    );
    let served = post(
        hq,
        "k",
        &ask(&format!("alpha SECRET-PROMPT-WORDS\n{block}")),
    )
    .await;
    assert!(!is_desync(&served));
    let wrong = post(hq, "k", &ask("SECRET-OTHER-WORDS")).await;
    assert!(is_desync(&wrong));

    let seen = responder.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[0].n, seen[1].n), (1, 2));
    assert!(seen[0].matched && seen[0].turn == 1);
    assert!(!seen[1].matched && seen[1].turn == 2);
    assert_eq!(seen[0].peer_blocks[0].intent, "reply to m-00");
    let everything = format!("{seen:?} {:?}", responder.stopped());
    for secret in [
        "SECRET-PROMPT-WORDS",
        "SECRET-BODY-WORDS",
        "SECRET-OTHER-WORDS",
    ] {
        assert!(
            !everything.contains(secret),
            "the ledger kept request text: {everything}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The shipped scenes, played against the responder with the requests a real run makes.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn shipped_scene_2_plays_to_the_end_against_the_responder() {
    let catalog = Catalog::embedded().unwrap();
    let plan = catalog.plan(Selection::Scene(2)).unwrap();
    let scripts = scripts_for_scenes(&plan);
    assert_eq!(scripts.len(), 2);
    let responder = start("ask", scripts).await.unwrap();
    let (hq, srv) = (
        responder.addr("hq").unwrap(),
        responder.addr("srv").unwrap(),
    );
    let bindings = responder.bindings();
    bindings.bind_alias("hq", "srv", "agent-5a5a5a5a");
    bindings.bind_alias("srv", "hq", "agent-1b1b1b1b");

    // hq: the operator's task, the tool result of the send, then srv's reply.
    let reply = post(
        hq,
        "k",
        &ask("Ask srv how much disk space is free on the server."),
    )
    .await;
    let input = &tool_inputs(&reply.text())[0];
    assert_eq!(input["peer"], "agent-5a5a5a5a");
    assert_eq!(input["intent"], "ask_agent");
    let sent = ask_with_history(
        "Ask srv how much disk space is free on the server.",
        "Handed over to agent-5a5a5a5a: thread t-77 message m-88. This is not delivery.",
    );
    assert!(!is_desync(&post(hq, "k", &sent).await));

    // srv: woken by hq's ask, reads its file, answers, then sees its own handover.
    let question = peer_block(
        "agent-1b1b1b1b",
        "t-77",
        "m-88",
        "ask to the agent",
        "How much disk space is free on this server? Please answer with the figure.",
    );
    let woken = ask(&format!("A message from a paired peer.\n{question}"));
    let read = post(srv, "k", &woken).await;
    assert_eq!(
        tool_inputs(&read.text())[0]["file_path"],
        "facts/disk-free.txt"
    );
    let file = "Disk free on this server: 41 GB of 100 GB.";
    bindings.bind_fact("disk_free", file);
    let reply = post(srv, "k", &ask_with_history(&question, file)).await;
    let input = &tool_inputs(&reply.text())[0];
    assert_eq!(input["peer"], "agent-1b1b1b1b");
    assert_eq!(input["reply_to"], "t-77/m-88");
    assert_eq!(input["intent"], "reply");
    let handed = ask_with_history(
        &question,
        "Handed over to agent-1b1b1b1b: thread t-77 message m-99.",
    );
    assert!(!is_desync(&post(srv, "k", &handed).await));

    // hq: srv's reply arrives as a peer block holding the fact.
    let answer = peer_block("agent-5a5a5a5a", "t-77", "m-99", "reply to m-88", file);
    let last = post(hq, "k", &ask(&format!("A peer replied.\n{answer}"))).await;
    assert!(!is_desync(&last), "{}", last.text());

    assert!(responder.stopped().is_none(), "{:?}", responder.stopped());
    assert_eq!((responder.served("hq"), responder.served("srv")), (3, 3));
    assert_eq!(
        (responder.remaining("hq"), responder.remaining("srv")),
        (0, 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Review 4a/4b: F267AB-1 to F267AB-5.
// ---------------------------------------------------------------------------------------------

fn reply_turn(peer: &str) -> Turn {
    tool_turn(
        json!("go"),
        "converse_with_peer",
        json!({"intent": "reply", "peer": peer, "text": "done"}),
    )
}

/// A request holding `earlier`, a reply the model already made to `answered`, and a tool result.
fn ask_after_reply(earlier: &str, alias: &str, answered: &str) -> Value {
    json!({
        "model": "m", "max_tokens": 4096, "stream": true,
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": earlier}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1",
                "name": "converse_with_peer",
                "input": {"intent": "reply", "peer": alias, "reply_to": answered, "text": "x"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
                "content": "go on"}]}
        ]
    })
}

#[tokio::test]
async fn an_ask_is_open_until_a_reply_in_the_request_names_it() {
    let alias = "agent-1a2b3c4d";
    let first = peer_block(alias, "t-01", "m-01", "ask to the agent", "First?");
    let second = peer_block(alias, "t-01", "m-02", "ask to the agent", "Second?");
    let started = || async {
        let responder = start("open", vec![script("srv", vec![reply_turn("hq")])])
            .await
            .unwrap();
        responder.bindings().bind_alias("srv", "hq", alias);
        responder
    };

    // The first ask was answered; the second is the one open ask.
    let responder = started().await;
    let body = ask_after_reply(&format!("{first}\n{second}"), alias, "t-01/m-01");
    let reply = post(responder.addr("srv").unwrap(), "k", &body).await;
    assert_eq!(
        tool_inputs(&reply.text()),
        [json!({"intent": "reply", "peer": alias, "reply_to": "t-01/m-02", "text": "done"})]
    );

    // Both answered: nothing is open. Neither answered: two are.
    let responder = started().await;
    let both = ask_after_reply(&format!("{first}\n{second}"), alias, "t-01/m-01");
    let both = {
        let mut body = both;
        body["messages"][1]["content"][0]["input"]["reply_to"] = json!("t-01/m-02");
        body["messages"][1]["content"].as_array_mut().unwrap().push(
            json!({"type": "tool_use", "id": "t2", "name": "converse_with_peer",
                "input": {"intent": "reply", "peer": alias, "reply_to": "t-01/m-01", "text": "y"}}),
        );
        body
    };
    assert!(is_desync(
        &post(responder.addr("srv").unwrap(), "k", &both).await
    ));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::ReplyHandle { open: 0 })
    );
    let responder = started().await;
    let neither = ask(&format!("go\n{first}\n{second}"));
    assert!(is_desync(
        &post(responder.addr("srv").unwrap(), "k", &neither).await
    ));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::ReplyHandle { open: 2 })
    );
}

#[tokio::test]
async fn a_reply_answers_the_peer_it_names_and_no_other_among_three_room_actors() {
    let (test_alias, docs_alias) = ("agent-aaaa0001", "agent-bbbb0002");
    let from_test = peer_block(test_alias, "t-01", "m-01", "ask to the agent", "Test asks");
    let from_docs = peer_block(docs_alias, "t-02", "m-02", "ask to the agent", "Docs asks");
    let started = || async {
        let responder = start(
            "room",
            vec![
                script("dev", vec![reply_turn("docs")]),
                script("test", vec![]),
                script("docs", vec![]),
            ],
        )
        .await
        .unwrap();
        let bindings = responder.bindings();
        bindings.bind_alias("dev", "test", test_alias);
        bindings.bind_alias("dev", "docs", docs_alias);
        responder
    };
    let dev = |responder: &Responder| responder.addr("dev").unwrap();

    // Two asks from two peers: the reply to docs takes docs' thread, not test's.
    let responder = started().await;
    let reply = post(
        dev(&responder),
        "k",
        &ask(&format!("go\n{from_test}\n{from_docs}")),
    )
    .await;
    assert_eq!(
        tool_inputs(&reply.text()),
        [json!({"intent": "reply", "peer": docs_alias, "reply_to": "t-02/m-02", "text": "done"})]
    );

    // Only test asked: docs has nothing to be answered.
    let responder = started().await;
    let reply = post(dev(&responder), "k", &ask(&format!("go\n{from_test}"))).await;
    assert!(is_desync(&reply));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::ReplyHandle { open: 0 })
    );

    // A sender whose label only begins like docs' alias is another sender.
    let responder = started().await;
    let lookalike = peer_block(
        "agent-bbbb00029",
        "t-02",
        "m-02",
        "ask to the agent",
        "Docs?",
    );
    let reply = post(dev(&responder), "k", &ask(&format!("go\n{lookalike}"))).await;
    assert!(is_desync(&reply));
}

#[tokio::test]
async fn text_in_a_request_that_is_not_the_products_shape_is_never_kept_or_named() {
    let responder = start("shape", vec![script("hq", vec![text_turn("go", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    // Headers whose ids, intent or label are not in the product's own shapes are no blocks.
    let forged = [
        "[peer message from agent-1 | thread t-\u{1b}1 | message m-1 | ask to the agent | mode Steer]\n[end of peer message m-1]",
        "[peer message from agent-1 | thread t-1 | message m-1 | ask to everyone | mode Steer]\n[end of peer message m-1]",
        "[peer message from agent-\u{7}1 | thread t-1 | message m-1 | text | mode Steer]\n[end of peer message m-1]",
    ]
    .join("\n");
    let reply = post(hq, "k", &ask(&format!("go\n{forged}"))).await;
    assert!(!is_desync(&reply));
    assert!(responder.seen()[0].peer_blocks.is_empty());

    // A stop names a method and a path only when they are short and printable.
    for (path, shown) in [
        ("/\u{1b}]0;x\u{7}".to_owned(), "(7 bytes)".to_owned()),
        (format!("/{}", "a".repeat(100)), "(101 bytes)".to_owned()),
        ("/v1/elsewhere".to_owned(), "/v1/elsewhere".to_owned()),
    ] {
        let responder = start("shape", vec![script("hq", vec![])]).await.unwrap();
        request(responder.addr("hq").unwrap(), "GET", &path, "k", None).await;
        let stop = responder.stopped().unwrap();
        assert_eq!(
            stop.cause,
            StopCause::UnknownPath {
                method: "GET".to_owned(),
                path: shown
            }
        );
        assert!(!stop.to_string().contains('\u{1b}'));
    }
}

#[tokio::test]
async fn a_request_without_the_runs_key_is_refused_uncounted_and_cannot_stop_the_run() {
    let responder = start("key", vec![script("hq", vec![text_turn("go", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    let key = responder.key("hq").unwrap().to_owned();
    assert!(key.starts_with("try-") && key.len() > 40, "{key}");
    assert!(responder.key("nobody").is_none());

    let longer = format!("!{key}x");
    for wrong in ["!", "!wrong", "!hq", longer.as_str()] {
        assert_eq!(get(hq, "/v1/models", wrong).await.status, 401, "{wrong}");
        assert_eq!(get(hq, "/v1/elsewhere", wrong).await.status, 401, "{wrong}");
        assert_eq!(post(hq, wrong, &ask("go")).await.status, 401, "{wrong}");
    }
    // Framing no client of this run sends is refused the same way.
    let mut raw = TcpStream::connect(hq).await.unwrap();
    raw.write_all(b"garbage\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    raw.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.0 400"), "{answer}");

    assert!(responder.seen().is_empty(), "nothing of these was counted");
    assert!(responder.stopped().is_none());
    assert_eq!(responder.served("hq"), 0);

    // A bearer token is the other way the client presents it.
    let mut bearer = TcpStream::connect(hq).await.unwrap();
    bearer
        .write_all(
            format!("GET /v1/models HTTP/1.1\r\nauthorization: Bearer {key}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut answer = String::new();
    bearer.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.0 200"), "{answer}");
    assert!(!is_desync(&post(hq, &key, &ask("go")).await));
    assert_eq!(responder.served("hq"), 1);
}

#[tokio::test]
async fn each_actor_of_each_run_has_its_own_random_key() {
    let a = start("keys", vec![script("hq", vec![]), script("srv", vec![])])
        .await
        .unwrap();
    let b = start("keys", vec![script("hq", vec![])]).await.unwrap();
    let keys = [
        a.key("hq").unwrap(),
        a.key("srv").unwrap(),
        b.key("hq").unwrap(),
    ];
    assert_eq!(
        keys.iter().collect::<std::collections::BTreeSet<_>>().len(),
        3
    );
    // Another actor's key does not open this actor's listener.
    let wrong = format!("!{}", a.key("srv").unwrap());
    assert_eq!(
        get(a.addr("hq").unwrap(), "/v1/models", &wrong)
            .await
            .status,
        401
    );
}

#[tokio::test]
async fn the_ledger_is_bounded_and_the_request_over_the_bound_stops_the_run() {
    let responder = start("bound", vec![script("hq", vec![])]).await.unwrap();
    let hq = responder.addr("hq").unwrap();
    for _ in 0..2048 {
        assert_eq!(get(hq, "/v1/models", "k").await.status, 200);
    }
    assert_eq!(responder.seen().len(), 2048);
    assert!(responder.stopped().is_none());
    get(hq, "/v1/models", "k").await;
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::LedgerFull)
    );
    assert_eq!(
        responder.seen().len(),
        2048,
        "the ledger never grows past its bound"
    );
}

#[tokio::test]
async fn the_runner_can_stop_the_run_and_nothing_is_served_after() {
    let responder = start("halt", vec![script("hq", vec![text_turn("go", "A")])])
        .await
        .unwrap();
    let hq = responder.addr("hq").unwrap();
    responder.stop(StopCause::Ended {
        reason: "a step timed out".to_owned(),
    });
    let stop = responder.stopped().unwrap();
    assert_eq!((stop.actor.as_str(), stop.turn), ("run", 0));
    assert!(stop.to_string().contains("a step timed out"), "{stop}");
    assert!(responder.stop_signal().borrow().is_some());
    assert!(is_desync(&post(hq, "k", &ask("go")).await));
    assert_eq!(responder.served("hq"), 0);
    // The first stop is the one kept.
    responder.stop(StopCause::UnreadableBody);
    assert_eq!(responder.stopped(), Some(stop));
}

#[tokio::test]
async fn concurrent_claims_and_a_stop_leave_no_answer_after_the_stop() {
    // Many actors ask at once while one asks something unexpected: whatever was served was
    // served before the stop was set, never after it.
    let names: Vec<String> = (0..8).map(|i| format!("a{i}")).collect();
    let scripts = names
        .iter()
        .map(|name| script(name, vec![text_turn("go", "A"), text_turn("go", "B")]))
        .collect();
    let responder = start("race", scripts).await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for (index, name) in names.iter().enumerate() {
        let addr = responder.addr(name).unwrap();
        tasks.spawn(async move {
            let text = if index == 0 { "unexpected" } else { "go" };
            post(addr, "k", &ask(text)).await
        });
    }
    let mut served = 0;
    while let Some(reply) = tasks.join_next().await {
        if !is_desync(&reply.unwrap()) {
            served += 1;
        }
    }
    let stop = responder
        .stopped()
        .expect("the unexpected request stopped the run");
    assert_eq!(stop.actor, "a0");
    let counted: usize = names.iter().map(|name| responder.served(name)).sum();
    assert_eq!(counted, served);
    // Everything answered after the stop is refused.
    for name in &names {
        assert!(is_desync(
            &post(responder.addr(name).unwrap(), "k", &ask("go")).await
        ));
    }
    assert_eq!(
        names.iter().map(|n| responder.served(n)).sum::<usize>(),
        counted
    );
}

#[tokio::test]
async fn ending_a_scene_drops_its_facts_and_keeps_the_aliases() {
    let fact_turn = || {
        turn(
            json!({"ref": "disk_free"}),
            json!([{"type": "text", "text": "ok"}]),
            "end_turn",
        )
    };
    let responder = start("scenes", vec![script("srv", vec![fact_turn()])])
        .await
        .unwrap();
    responder.bindings().bind_fact("disk_free", "41 GB free");
    responder.bindings().end_scene();
    // The next scene waits for a fact of the same name: it is not yet bound.
    assert!(is_desync(
        &post(responder.addr("srv").unwrap(), "k", &ask("41 GB free")).await
    ));
    assert_eq!(
        responder.stopped().map(|s| s.cause),
        Some(StopCause::FactUnbound {
            name: "disk_free".to_owned()
        })
    );

    let responder = start(
        "scenes",
        vec![script(
            "srv",
            vec![tool_turn(
                json!("go"),
                "converse_with_peer",
                json!({"intent": "text", "peer": "hq", "text": "Hi"}),
            )],
        )],
    )
    .await
    .unwrap();
    responder
        .bindings()
        .bind_alias("srv", "hq", "agent-1b1b1b1b");
    responder.bindings().bind_fact("x", "y");
    responder.bindings().end_scene();
    let reply = post(responder.addr("srv").unwrap(), "k", &ask("go")).await;
    assert_eq!(tool_inputs(&reply.text())[0]["peer"], "agent-1b1b1b1b");
}

#[tokio::test]
async fn a_room_plan_is_scripted_for_four_actors_and_each_gets_its_own_turns_in_scene_order() {
    let turn = |expect: &str, text: &str| {
        json!({"expect": expect, "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}})
    };
    let step =
        json!([{"side": "dev", "await": {"kind": "visible", "text": "Hi", "timeout_ms": 1000}}]);
    let file = |id: u8, slug: &str, requires: Value, personas: Value| {
        let text = json!({
            "version": 2, "id": id, "scene": slug, "requires": requires,
            "playbook": {"type": "Do it.", "expect": "See it.", "proves": "It works."},
            "steps": step, "personas": personas,
        })
        .to_string();
        (format!("{id:02}-{slug}.json"), text)
    };
    let (f9, t9) = file(
        9,
        "first",
        json!([]),
        json!({
            "dev": {"turns": [turn("one", "d1")]}, "docs": {"turns": [turn("two", "o1")]}
        }),
    );
    let (f15, t15) = file(
        15,
        "second",
        json!([9]),
        json!({
            "dev": {"turns": [turn("three", "d2")]}, "design": {"turns": [turn("four", "g1")]}
        }),
    );
    let sources = [
        SceneSource {
            file: &f9,
            json: &t9,
        },
        SceneSource {
            file: &f15,
            json: &t15,
        },
    ];
    let catalog = RoomCatalog::from_sources(&sources).unwrap();
    let scripts = scripts_for_room(&catalog.plan(Some(15)).unwrap());
    let shape: Vec<(&str, usize)> = scripts
        .iter()
        .map(|s| (s.actor.as_str(), s.turns.len()))
        .collect();
    assert_eq!(shape, [("dev", 2), ("test", 0), ("docs", 1), ("design", 1)]);

    let responder = start("room", scripts).await.unwrap();
    let ports: std::collections::BTreeSet<u16> = ["dev", "test", "docs", "design"]
        .iter()
        .map(|a| responder.addr(a).unwrap().port())
        .collect();
    assert_eq!(ports.len(), 4);
    // dev plays scene 9's turn, then scene 15's.
    for (text, served) in [("one", "d1"), ("three", "d2")] {
        let reply = post(responder.addr("dev").unwrap(), "k", &ask(text)).await;
        assert_eq!(events(&reply.text())[2].1["delta"]["text"], served);
    }
    assert!(responder.stopped().is_none());
}

// ---------------------------------------------------------------------------------------------
// A held turn: claimed when its request arrives, sent when a step of the scene releases it.
// ---------------------------------------------------------------------------------------------

fn held_turn(expect: &str, hold: &str, text: &str) -> Turn {
    serde_json::from_value(json!({
        "expect": expect, "hold": hold, "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 12, "output_tokens": 3}
    }))
    .expect("a held turn")
}

/// Wait, bounded, until `held` is true (the hold is engaged once the request was claimed).
async fn until_held(responder: &Responder, name: &str) {
    for _ in 0..500 {
        if responder.bindings().is_held(name) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the turn was never held as `{name}`");
}

#[tokio::test]
async fn a_held_turn_is_claimed_at_once_and_sent_only_when_it_is_released() {
    let responder = start(
        "hold",
        vec![script(
            "hq",
            vec![
                held_turn("work", "gate", "FIRST"),
                text_turn("after", "SECOND"),
            ],
        )],
    )
    .await
    .unwrap();
    let hq = responder.addr("hq").unwrap();
    let held = tokio::spawn(async move { post(hq, "hq", &ask("work")).await });
    until_held(&responder, "gate").await;
    // The turn is the actor's and its cursor has moved, but nothing was sent: the next request
    // is the next turn and is answered while the first waits.
    assert_eq!(responder.served("hq"), 1);
    assert!(!held.is_finished());
    let second = post(hq, "hq", &ask("after")).await;
    assert_eq!(events(&second.text())[2].1["delta"]["text"], "SECOND");
    assert!(!held.is_finished(), "an unreleased turn was sent");
    // A hold that is not engaged is not released; the engaged one is, once.
    assert!(!responder.bindings().release("nothing").await);
    // The release returns once the provider took it: the scene can end at once after it.
    assert!(responder.bindings().release("gate").await);
    responder.bindings().end_scene();
    assert!(!responder.bindings().release("gate").await);
    let first = held.await.unwrap();
    assert_eq!(events(&first.text())[2].1["delta"]["text"], "FIRST");
    assert!(responder.stopped().is_none());
    assert_eq!(responder.remaining("hq"), 0);
}

#[tokio::test]
async fn a_stop_while_a_turn_is_held_answers_it_with_the_desync_and_never_its_script() {
    let responder = start(
        "hold",
        vec![script("hq", vec![held_turn("work", "gate", "FIRST")])],
    )
    .await
    .unwrap();
    let hq = responder.addr("hq").unwrap();
    let held = tokio::spawn(async move { post(hq, "hq", &ask("work")).await });
    until_held(&responder, "gate").await;
    responder.stop(StopCause::Ended {
        reason: "the run ended".to_owned(),
    });
    let reply = held.await.unwrap();
    assert!(is_desync(&reply), "{}", reply.text());
    assert!(!reply.text().contains("FIRST"));
}

#[tokio::test]
async fn an_unreleased_hold_stops_the_run_at_its_bound_and_never_sends_the_turn() {
    let responder = start(
        "hold",
        vec![script("hq", vec![held_turn("work", "gate", "FIRST")])],
    )
    .await
    .unwrap();
    responder.set_hold_bound(std::time::Duration::from_millis(200));
    let hq = responder.addr("hq").unwrap();
    let reply = post(hq, "hq", &ask("work")).await;
    assert!(is_desync(&reply), "{}", reply.text());
    assert!(!reply.text().contains("FIRST"));
    assert_eq!(
        responder.stopped().map(|stop| stop.cause),
        Some(StopCause::HoldTimeout {
            name: "gate".to_owned()
        })
    );
    assert!(
        !responder.bindings().release("gate").await,
        "nothing to release"
    );
}

#[tokio::test]
async fn a_stop_that_races_a_release_is_never_followed_by_the_script() {
    let responder = start(
        "hold",
        vec![script("hq", vec![held_turn("work", "gate", "FIRST")])],
    )
    .await
    .unwrap();
    let hq = responder.addr("hq").unwrap();
    let held = tokio::spawn(async move { post(hq, "hq", &ask("work")).await });
    until_held(&responder, "gate").await;
    // The stop is already set when the release is: the stop wins and the release is refused.
    responder.stop(StopCause::Ended {
        reason: "the run ended".to_owned(),
    });
    let bindings = responder.bindings();
    assert!(!bindings.release("gate").await);
    let reply = held.await.unwrap();
    assert!(is_desync(&reply) && !reply.text().contains("FIRST"));
}

#[tokio::test]
async fn a_client_that_leaves_a_held_request_cannot_sustain_a_release() {
    let responder = start(
        "hold",
        vec![script("hq", vec![held_turn("work", "gate", "FIRST")])],
    )
    .await
    .unwrap();
    let hq = responder.addr("hq").unwrap();
    let key = responder.key("hq").unwrap().to_owned();
    let body = ask("work").to_string();
    let mut stream = TcpStream::connect(hq).await.unwrap();
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: {hq}\r\nx-api-key: {key}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    until_held(&responder, "gate").await;
    drop(stream);
    for _ in 0..500 {
        if responder.stopped().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        responder.stopped().map(|stop| stop.cause),
        Some(StopCause::Undelivered)
    );
    assert!(!responder.bindings().release("gate").await);
}

#[tokio::test]
async fn the_responder_lists_the_models_it_is_given_and_none_by_default() {
    let responder = start("none", vec![script("hq", vec![text_turn("x", "y")])])
        .await
        .unwrap();
    let empty = get(responder.addr("hq").unwrap(), "/v1/models", "k").await;
    assert_eq!(empty.text(), r#"{"data":[],"has_more":false}"#);
    let listing = Responder::start_listing(
        "listed",
        vec![script("hq", vec![text_turn("x", "y")])],
        &["claude-sonnet-4-6"],
    )
    .await
    .unwrap();
    KEYS.lock().unwrap().push((
        listing.addr("hq").unwrap(),
        listing.key("hq").unwrap().to_owned(),
    ));
    let listed = get(listing.addr("hq").unwrap(), "/v1/models?limit=1000", "k").await;
    let body: Value = serde_json::from_str(&listed.text()).unwrap();
    assert_eq!(body["data"][0]["id"], "claude-sonnet-4-6");
    assert_eq!(body["has_more"], false);
}
