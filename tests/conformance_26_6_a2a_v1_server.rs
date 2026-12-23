//! Story 26.6, slice 3: the A2A 1.0 server beside 0.3, on the real listener.
//!
//! Every assertion enters through HTTP on a socket served by the production
//! `serve_with_options` (TLS and API keys for the policy and scope matrix, as
//! the shipped listener demands off loopback), or through the built `rustain`
//! binary reading a real `.rustain/a2a.json`. The execution core behind the
//! `InboundPeerRuntime` seam is scripted: it counts `start` and
//! `request_admission_approval`, which is exactly what "no work and no approval"
//! means at that seam. The reference Python SDK clients (1.4.1 native, 0.3.24
//! legacy) are the real peers of the keystone test; they run when the
//! interpreters are named in `RUSTAIN_A2A_V1_REFERENCE_PYTHON` and
//! `RUSTAIN_A2A_V03_REFERENCE_PYTHON` and say so loudly when they are not.

#![cfg(all(feature = "a2a", unix))]

#[allow(dead_code)]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustain::adapters::a2a::admission::A2aAdmissionPolicy;
use rustain::adapters::a2a::auth::{A2aServerAuth, A2aServerSecurity, API_KEY_HEADER, ApiKeySet};
use rustain::adapters::a2a::card_cache::SignedCardCache;
use rustain::adapters::a2a::item_capability::{ItemCapabilityKey, derive_item_capability};
use rustain::adapters::a2a::jws::verify_card_value;
use rustain::adapters::a2a::server::{ListenerOptions, ServeConfig, serve_with_options};
use rustain::adapters::a2a::transparency::TransparencySink;
use rustain::adapters::rap::{AgentSigner, IdentityKeyStore};
use rustain::domain::models::capability_registry::CapabilityRegistry;
use rustain::domain::models::{
    AgentId, JournalRecord, NodeState, PinnedKey, PinnedKeyAlgorithm, PolicyPrincipal, RoomEvent,
    SemanticMessageType,
};
use rustain::domain::ports::{
    InboundApprovalDecision, InboundApprovalTicket, InboundPeerError, InboundPeerRuntime,
    InboundPeerTask, PeerResponsePolicy, StagedPeerResult,
};
use rustain::infrastructure::subagent::{NodeJournal, NodeRoomJournal};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

const ANSWER: &str = "the scripted host finished the work";
const BUDGET: Duration = Duration::from_secs(20);

// ── the scripted execution core behind the runtime seam ─────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    /// Every task completes at once.
    Instant,
    /// Every task stays `running` until the test completes it or it is cancelled.
    Hold,
    /// The reference-client script: the first task hangs until cancelled, the
    /// second completes after 150 ms, the third after 300 ms, later ones at once.
    Sdk,
}

struct ScriptRuntime {
    script: Script,
    /// Whether this runtime enforces per-sender consent, as the shipped daemon
    /// composition does.
    consent: bool,
    /// Every `start` ever made: "no work was dispatched" reads this.
    starts: AtomicUsize,
    /// Where in the script the next `start` falls (the SDK script restarts).
    position: AtomicUsize,
    approvals: AtomicUsize,
    held: parking_lot::Mutex<Vec<Arc<watch::Sender<NodeState>>>>,
    gates: parking_lot::Mutex<Vec<oneshot::Sender<InboundApprovalDecision>>>,
}

impl ScriptRuntime {
    fn new(script: Script, consent: bool) -> Arc<Self> {
        Arc::new(Self {
            script,
            consent,
            starts: AtomicUsize::new(0),
            position: AtomicUsize::new(0),
            approvals: AtomicUsize::new(0),
            held: parking_lot::Mutex::new(Vec::new()),
            gates: parking_lot::Mutex::new(Vec::new()),
        })
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    fn approvals(&self) -> usize {
        self.approvals.load(Ordering::SeqCst)
    }

    fn restart_script(&self) {
        self.position.store(0, Ordering::SeqCst);
    }

    fn grant(&self, index: usize) {
        let gate = self.gates.lock().remove(index);
        let _ = gate.send(InboundApprovalDecision::AllowOnce);
    }

    fn complete_held(&self) {
        for sender in self.held.lock().iter() {
            let _ = sender.send(NodeState::Completed);
        }
    }
}

#[async_trait::async_trait]
impl InboundPeerRuntime for ScriptRuntime {
    fn response_policy(
        &self,
        _principal: &PolicyPrincipal,
        _message_type: SemanticMessageType,
    ) -> PeerResponsePolicy {
        PeerResponsePolicy::default()
    }

    fn enforces_sender_consent(&self) -> bool {
        self.consent
    }

    async fn start(
        &self,
        _task: InboundPeerTask,
        cancel: CancellationToken,
    ) -> Result<watch::Receiver<NodeState>, InboundPeerError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let call = self.position.fetch_add(1, Ordering::SeqCst);
        let delay = match (self.script, call) {
            (Script::Instant, _) | (Script::Sdk, 3..) => {
                let (_sender, receiver) = watch::channel(NodeState::Completed);
                return Ok(receiver);
            }
            (Script::Sdk, 1) => Some(Duration::from_millis(150)),
            (Script::Sdk, 2) => Some(Duration::from_millis(300)),
            (Script::Hold, _) | (Script::Sdk, 0) => None,
        };
        let (sender, receiver) = watch::channel(NodeState::Running);
        let sender = Arc::new(sender);
        if delay.is_none() {
            self.held.lock().push(sender.clone());
        }
        tokio::spawn(async move {
            let finish = async {
                match delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = cancel.cancelled() => { let _ = sender.send(NodeState::Cancelled); }
                () = finish => { let _ = sender.send(NodeState::Completed); }
            }
        });
        Ok(receiver)
    }

    async fn request_admission_approval(
        &self,
        _principal: &PolicyPrincipal,
        _summary: &str,
    ) -> Result<InboundApprovalTicket, InboundPeerError> {
        self.approvals.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.gates.lock().push(sender);
        Ok(InboundApprovalTicket {
            pending: true,
            decision: receiver,
        })
    }

    async fn take_result(&self, _node_id: &AgentId) -> Option<StagedPeerResult> {
        Some(StagedPeerResult {
            text: ANSWER.to_owned(),
            authorship: rustain::domain::models::Authorship::AgentComposed,
            send_authorization: rustain::domain::models::SendAuthorization::Automatic,
        })
    }

    async fn disclosure_forbidden_fragments(&self) -> Vec<String> {
        Vec::new()
    }

    async fn reconcile_orphaned_tasks(&self, _subagent_type: &str) -> Vec<AgentId> {
        Vec::new()
    }
}

// ── the listener harness ────────────────────────────────────────────────────

struct Options {
    policy: A2aAdmissionPolicy,
    allow_v1: bool,
    /// `None` is a discovery-only listener (no execution core).
    runtime: Option<Arc<ScriptRuntime>>,
    /// TLS plus two API keys, as off loopback; otherwise plaintext loopback.
    credentialed: bool,
}

struct Host {
    base: String,
    client: reqwest::Client,
    // Read only by the `test-instrumentation` signature-count assertions.
    #[cfg_attr(not(feature = "test-instrumentation"), allow(dead_code))]
    cards: Arc<SignedCardCache>,
    journal: Arc<NodeJournal>,
    pin: PinnedKey,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dirs: Vec<tempfile::TempDir>,
}

const KEY_A: &str = "key-a-for-the-first-credential";
const KEY_B: &str = "key-b-for-the-second-credential";

async fn host(options: Options) -> Host {
    let workspace = tempfile::tempdir().expect("workspace");
    let keys = tempfile::tempdir().expect("keys");
    let signer: AgentSigner = IdentityKeyStore::new(keys.path())
        .load_or_generate()
        .expect("identity");
    let pin = PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        URL_SAFE_NO_PAD.encode(&signer.identity().public_key),
        Some(signer.identity().peer_id.to_string()),
    );
    let journal = Arc::new(
        NodeJournal::open_workspace(workspace.path())
            .await
            .expect("journal"),
    );
    let room: Arc<dyn rustain::domain::ports::RoomJournal> =
        Arc::new(NodeRoomJournal::new(journal.clone(), None));
    let mut dirs = vec![workspace, keys];
    let (listener, security, scheme) = if options.credentialed {
        let tls_dir = tempfile::tempdir().expect("tls");
        let cert =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("certificate");
        let (cert_path, key_path) = (
            tls_dir.path().join("cert.pem"),
            tls_dir.path().join("key.pem"),
        );
        std::fs::write(&cert_path, cert.cert.pem()).expect("cert");
        std::fs::write(&key_path, cert.signing_key.serialize_pem()).expect("key");
        let material =
            rustain::adapters::a2a::tls::load_tls_material(&cert_path, &key_path).expect("tls");
        dirs.push(tls_dir);
        (
            tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap(),
            A2aServerSecurity {
                tls: Some(material),
                auth: Some(A2aServerAuth::ApiKey(ApiKeySet::unbound(vec![
                    KEY_A.into(),
                    KEY_B.into(),
                ]))),
                thread_reads: Default::default(),
            },
            "https",
        )
    } else {
        (
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            A2aServerSecurity::default(),
            "http",
        )
    };
    let port = listener.local_addr().unwrap().port();
    let cards = Arc::new(SignedCardCache::new());
    let runtime: Option<Arc<dyn InboundPeerRuntime>> = options
        .runtime
        .map(|runtime| runtime as Arc<dyn InboundPeerRuntime>);
    let cancel = CancellationToken::new();
    let config = ServeConfig {
        registry: Arc::new(CapabilityRegistry::new(None)),
        signer,
        security,
        runtime,
        transparency: Arc::new(TransparencySink::new(room)),
        policy: options.policy,
        workspace: dirs[0].path().to_path_buf(),
        advertised_host: options.credentialed.then(|| format!("localhost:{port}")),
        cards: cards.clone(),
    };
    let task = tokio::spawn(serve_with_options(
        listener,
        config,
        ListenerOptions {
            allow_v1: options.allow_v1,
        },
        cancel.child_token(),
    ));
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .expect("client");
    Host {
        base: format!("{scheme}://127.0.0.1:{port}"),
        client,
        cards,
        journal,
        pin,
        cancel,
        task,
        _dirs: dirs,
    }
}

struct Reply {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("not json ({error}): {}", self.body))
    }
}

impl Host {
    async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(BUDGET, self.task).await;
    }

    async fn card(&self, version: Option<&str>) -> Reply {
        let mut request = self
            .client
            .get(format!("{}/.well-known/agent-card.json", self.base));
        if let Some(version) = version {
            request = request.header("A2A-Version", version);
        }
        Self::reply(request).await
    }

    /// One JSON-RPC POST as `key` with the `A2A-Version` header `version`.
    async fn post(&self, key: Option<&str>, version: Option<&str>, body: &Value) -> Reply {
        let mut request = self.client.post(format!("{}/", self.base)).json(body);
        if let Some(key) = key {
            request = request.header(API_KEY_HEADER, key);
        }
        if let Some(version) = version {
            request = request.header("A2A-Version", version);
        }
        Self::reply(request).await
    }

    async fn reply(request: reqwest::RequestBuilder) -> Reply {
        let response = request.send().await.expect("http");
        Reply {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: response.text().await.expect("body"),
        }
    }

    /// The recipient items this host's journal holds: "item creation".
    async fn received_items(&self) -> usize {
        self.journal
            .load()
            .await
            .expect("journal loads")
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry.record,
                    JournalRecord::Room(RoomEvent::RecipientItemReceived { .. })
                )
            })
            .count()
    }
}

fn legacy_send(id: u64, message_id: &str, text: &str, metadata: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "message/send",
        "params": { "message": {
            "kind": "message", "messageId": message_id, "role": "user",
            "parts": [{ "kind": "text", "text": text }], "metadata": metadata,
        }},
    })
}

fn native_send(id: u64, message_id: &str, text: &str, metadata: Value, immediate: bool) -> Value {
    let mut params = json!({ "message": {
        "messageId": message_id, "role": "ROLE_USER",
        "parts": [{ "text": text }], "metadata": metadata,
    }});
    if immediate {
        params["configuration"] = json!({ "returnImmediately": true });
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "SendMessage", "params": params })
}

fn task_call(id: u64, method: &str, task: &str, capability: Option<&str>) -> Value {
    let mut params = json!({ "id": task });
    if let Some(capability) = capability {
        params["metadata"] = json!({ "x-rustain-item-capability": capability });
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn capability(task: &str) -> String {
    derive_item_capability(&ItemCapabilityKey::from_file_bytes(&[0xA7; 32]), task)
        .as_wire_str()
        .to_owned()
}

fn stranger(task: &str) -> String {
    derive_item_capability(&ItemCapabilityKey::from_file_bytes(&[0xEE; 32]), task)
        .as_wire_str()
        .to_owned()
}

fn with_capability(task: &str) -> Value {
    json!({ "x-rustain-item-capability": capability(task) })
}

async fn until<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + BUDGET;
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The legacy `state` or the native `status.state` of a task value.
fn state_of(task: &Value) -> &str {
    task["status"]["state"].as_str().expect("a task state")
}

// ── AC1: nothing changes until the listener opts in ─────────────────────────

#[tokio::test]
async fn existing_roster_and_listener_stay_legacy_until_independently_enabled() {
    // D-133 (2026-12-18): the switch is read from the USER PROFILE only
    // (`[tools.config.a2a_server] allow_v1`), absent or false is off, and it is
    // independent of any roster peer's `allow_v1`. A workspace `a2a.json` that
    // carries `allowV1` (listener or peer) is never read.
    use rustain::adapters::a2a::config::{
        extract_profile_a2a_server_allow_v1, workspace_ignored_authority_notices,
    };
    let profile = |text: &str| {
        let value: toml::Value = toml::from_str(text).unwrap();
        extract_profile_a2a_server_allow_v1(Some(&value)).unwrap()
    };
    assert!(!profile(""));
    assert!(!profile("[a2a_server]\nadmission = \"allow\"\n"));
    assert!(!profile("[a2a_server]\nallow_v1 = false\n"));
    assert!(profile("[a2a_server]\nallow_v1 = true\n"));
    assert!(profile("[a2a_server]\nallowV1 = true\n"));
    assert!(
        !profile("[a2a.p]\nurl = \"https://p.example/a2a\"\nallow_v1 = true\n"),
        "a roster peer's allow_v1 never turns the listener on"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a2a.json");
    std::fs::write(&path, r#"{"server":{"admission":"allow","allowV1":true}}"#).unwrap();
    // OD-2: the workspace's `admission` is no more read than its `allowV1`.
    let config = rustain::adapters::a2a::config::resolve_a2a_server_config(&path, None)
        .unwrap()
        .unwrap();
    assert_eq!(config.admission, A2aAdmissionPolicy::Deny);
    let notices = workspace_ignored_authority_notices(&path);
    assert_eq!(
        notices
            .iter()
            .filter(|line| line.contains("A2A 1.0"))
            .count(),
        1,
        "the ignored workspace switch is reported, once: {notices:?}"
    );

    // Off: the listener's bytes and refusals are exactly today's.
    let runtime = ScriptRuntime::new(Script::Instant, false);
    let off = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: false,
        runtime: Some(runtime.clone()),
        credentialed: false,
    })
    .await;
    let plain = off.card(None).await;
    let asked_native = off.card(Some("1.0")).await;
    let asked_unknown = off.card(Some("9.9")).await;
    assert_eq!(plain.status, 200);
    assert_eq!(
        plain.body, asked_native.body,
        "the card ignores the version"
    );
    assert_eq!(plain.body, asked_unknown.body);
    assert_eq!(asked_unknown.status, 200);
    let card = plain.json();
    assert!(card.get("url").is_none() && card.get("preferredTransport").is_none());
    assert_eq!(card["supportedInterfaces"][0]["protocolVersion"], "0.3");
    assert!(
        plain.headers.get("vary").is_none(),
        "no negotiation is advertised"
    );
    #[cfg(feature = "test-instrumentation")]
    assert_eq!(off.cards.signature_count(), 1);
    verify_card_value(&plain.body, &off.pin).expect("the legacy card verifies with the pin");

    let refused = off
        .post(
            None,
            Some("1.0"),
            &native_send(1, "m-native", "do it", json!({}), true),
        )
        .await
        .json();
    assert_eq!(refused["error"]["code"], -32009);
    assert_eq!(
        refused["error"]["message"],
        "A2A protocol version not supported: this agent serves A2A 0.3 on this interface; send \
         `A2A-Version: 0.3` or omit it"
    );
    assert!(refused["error"].get("data").is_none());
    assert_eq!(refused["id"], 1);
    let unknown_method = off
        .post(
            None,
            None,
            &native_send(2, "m-native-2", "do it", json!({}), true),
        )
        .await
        .json();
    assert_eq!(
        unknown_method["error"]["code"], -32601,
        "SendMessage is no 0.3 method"
    );
    assert_eq!(
        (
            runtime.starts(),
            runtime.approvals(),
            off.received_items().await
        ),
        (0, 0, 0)
    );
    let legacy = off
        .post(None, None, &legacy_send(3, "m-legacy", "do it", json!({})))
        .await
        .json();
    assert_eq!(legacy["result"]["kind"], "task");
    assert!(
        legacy["result"].get("contextId").is_none(),
        "without the setting the task is today's bytes"
    );
    assert_eq!(runtime.starts(), 1);
    off.stop().await;

    // On: legacy clients still get the legacy wire and a discoverable card.
    let runtime = ScriptRuntime::new(Script::Instant, false);
    let on = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: false,
    })
    .await;
    let dual = on.card(None).await.json();
    assert_eq!(dual["url"], dual["supportedInterfaces"][0]["url"]);
    assert_eq!(dual["preferredTransport"], "JSONRPC");
    assert_eq!(dual["supportedInterfaces"][0]["protocolVersion"], "0.3");
    let legacy = on
        .post(
            None,
            None,
            &legacy_send(1, "m-on-legacy", "do it", json!({})),
        )
        .await
        .json();
    assert_eq!(legacy["result"]["kind"], "task");
    assert!(matches!(
        state_of(&legacy["result"]),
        "working" | "completed"
    ));
    assert_eq!(
        legacy["result"]["contextId"], "m-on-legacy",
        "a dual listener names the context the 0.3 Task requires"
    );
    on.stop().await;
}

// ── AC5: negotiated discovery, one signature per representation ─────────────

#[tokio::test]
async fn negotiated_discovery_never_serves_one_dialects_signature_with_the_others_body() {
    let on = host(Options {
        policy: A2aAdmissionPolicy::Deny,
        allow_v1: true,
        runtime: None,
        credentialed: true,
    })
    .await;
    // Interleave the representations: every answer stays its own, byte for byte.
    let mut native_bytes = None;
    let mut legacy_bytes = None;
    for round in 0..4 {
        let (native, legacy) = if round % 2 == 0 {
            (on.card(Some("1.0")).await, on.card(None).await)
        } else {
            let legacy = on.card(Some("0.3")).await;
            (on.card(Some("1.0")).await, legacy)
        };
        for reply in [&native, &legacy] {
            assert_eq!(reply.status, 200);
            assert_eq!(reply.headers["vary"], "A2A-Version");
        }
        let native_card = verify_card_value(&native.body, &on.pin).expect("native verifies");
        let legacy_card = verify_card_value(&legacy.body, &on.pin).expect("legacy verifies");
        assert_eq!(
            native_card["supportedInterfaces"][0]["protocolVersion"],
            "1.0"
        );
        assert_eq!(
            native_card["supportedInterfaces"][1]["protocolVersion"],
            "0.3"
        );
        assert!(
            native_card.get("url").is_none() && native_card.get("preferredTransport").is_none()
        );
        assert!(
            native_card["securitySchemes"]["apiKey"]
                .get("apiKeySecurityScheme")
                .is_some()
        );
        assert_eq!(
            native_card["securityRequirements"][0]["schemes"]["apiKey"],
            json!({})
        );
        assert!(
            legacy_card["securitySchemes"]["apiKey"]
                .get("apiKeySecurityScheme")
                .is_none()
        );
        assert_eq!(
            legacy_card["url"],
            native_card["supportedInterfaces"][0]["url"]
        );
        assert_eq!(legacy_card["preferredTransport"], "JSONRPC");
        assert_eq!(
            legacy_card["supportedInterfaces"][0]["protocolVersion"],
            "0.3"
        );
        assert!(legacy_card["security"].is_array());
        assert_eq!(
            *native_bytes.get_or_insert(native.body.clone()),
            native.body
        );
        assert_eq!(
            *legacy_bytes.get_or_insert(legacy.body.clone()),
            legacy.body
        );
    }
    assert_ne!(native_bytes, legacy_bytes);
    #[cfg(feature = "test-instrumentation")]
    assert_eq!(
        on.cards.signature_count(),
        2,
        "each representation is signed once and cached under its own scope"
    );
    // A version the listener does not serve gets no card, and says it varies.
    for unsupported in ["2.0", "0.2", "x", "1"] {
        let reply = on.card(Some(unsupported)).await;
        assert_eq!(reply.status, 406, "{unsupported}");
        assert!(reply.body.is_empty());
        assert_eq!(reply.headers["vary"], "A2A-Version");
    }
    #[cfg(feature = "test-instrumentation")]
    assert_eq!(on.cards.signature_count(), 2);
    on.stop().await;
}

// ── AC6: unsupported versions and the other dialect's methods ───────────────

#[tokio::test]
async fn wrong_version_or_method_never_dispatches() {
    let runtime = ScriptRuntime::new(Script::Instant, true);
    let on = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: true,
    })
    .await;
    let native = native_send(1, "m-wrong", "do it", json!({}), true);
    let legacy = legacy_send(2, "m-wrong", "do it", json!({}));
    // Unknown or malformed versions: -32009 over HTTP 200, whichever method.
    for version in [
        "2.0", "0.2", "1", "1.", "v1.0", "1.0.x", "1.a", "01.0 0", "3",
    ] {
        for body in [&native, &legacy] {
            let reply = on.post(Some(KEY_A), Some(version), body).await;
            assert_eq!(reply.status, 200, "{version}");
            let error = &reply.json()["error"];
            assert_eq!(error["code"], -32009, "{version}");
            assert_eq!(error["data"][0]["reason"], "VERSION_NOT_SUPPORTED");
            assert!(error["message"].as_str().unwrap().contains("1.0"));
        }
    }
    // Non-ASCII header bytes never fall through to a default.
    let raw = on
        .client
        .post(format!("{}/", on.base))
        .header(API_KEY_HEADER, KEY_A)
        .header(
            "A2A-Version",
            reqwest::header::HeaderValue::from_bytes(b"1.0\xff").unwrap(),
        )
        .json(&native)
        .send()
        .await
        .unwrap();
    assert_eq!(raw.json::<Value>().await.unwrap()["error"]["code"], -32009);
    // The query form selects too, and an unsupported one is refused.
    let queried = on
        .client
        .post(format!("{}/?A2A-Version=2.0", on.base))
        .header(API_KEY_HEADER, KEY_A)
        .json(&native)
        .send()
        .await
        .unwrap();
    assert_eq!(
        queried.json::<Value>().await.unwrap()["error"]["code"],
        -32009
    );
    // An unsupported-version notification cannot do work.
    let notification = json!({
        "jsonrpc": "2.0", "method": "SendMessage",
        "params": native["params"].clone(),
    });
    let reply = on.post(Some(KEY_A), Some("2.0"), &notification).await;
    assert_eq!(reply.json()["error"]["code"], -32009);
    // A valid version with the other dialect's method: -32601, the request id.
    let cases = [
        (Some("1.0"), legacy.clone(), 2),
        (Some("1.0"), task_call(3, "tasks/get", "m-wrong", None), 3),
        (
            Some("1.0"),
            task_call(4, "tasks/cancel", "m-wrong", None),
            4,
        ),
        (
            Some("1.0"),
            json!({"jsonrpc":"2.0","id":5,"method":"x-rustain-items/list"}),
            5,
        ),
        (
            Some("1.0"),
            json!({"jsonrpc":"2.0","id":6,"method":"x-rustain-items/retract","params":{"itemId":"i"}}),
            6,
        ),
        (
            Some("1.0"),
            json!({"jsonrpc":"2.0","id":7,"method":"SendStreamingMessage","params":{}}),
            7,
        ),
        (Some("0.3"), native.clone(), 1),
        (None, task_call(8, "GetTask", "m-wrong", None), 8),
        (
            Some("0.3.2"),
            task_call(9, "CancelTask", "m-wrong", None),
            9,
        ),
    ];
    for (version, body, id) in cases {
        let reply = on.post(Some(KEY_A), version, &body).await;
        assert_eq!(reply.status, 200);
        let value = reply.json();
        assert_eq!(value["error"]["code"], -32601, "{body}");
        assert_eq!(value["id"], id);
    }
    // The same applies to the notification forms: nothing runs.
    for (version, method) in [
        (Some("1.0"), "message/send"),
        (None, "SendMessage"),
        (Some("1.0"), "tasks/cancel"),
    ] {
        let notification = json!({
            "jsonrpc": "2.0", "method": method,
            "params": if method == "SendMessage" { native["params"].clone() } else { legacy["params"].clone() },
        });
        assert_eq!(
            on.post(Some(KEY_A), version, &notification).await.status,
            204
        );
    }
    assert_eq!(
        (
            runtime.starts(),
            runtime.approvals(),
            on.received_items().await
        ),
        (0, 0, 0),
        "no work, no approval and no item for any of the refusals above"
    );
    // Missing or empty version, a patch, and the header outranking the query
    // all keep the existing legacy profile; a positive 1.0 request succeeds.
    let ok = on
        .post(
            Some(KEY_A),
            None,
            &legacy_send(10, "m-a", "do it", json!({})),
        )
        .await;
    assert_eq!(ok.json()["result"]["kind"], "task");
    let empty = on
        .post(
            Some(KEY_A),
            Some(" "),
            &legacy_send(11, "m-b", "do it", json!({})),
        )
        .await;
    assert_eq!(empty.json()["result"]["kind"], "task");
    let patch = on
        .post(
            Some(KEY_A),
            Some("0.3.9"),
            &legacy_send(12, "m-c", "do it", json!({})),
        )
        .await;
    assert_eq!(patch.json()["result"]["kind"], "task");
    let outranked = on
        .client
        .post(format!("{}/?A2A-Version=2.0", on.base))
        .header(API_KEY_HEADER, KEY_A)
        .header("A2A-Version", "0.3")
        .json(&legacy_send(13, "m-d", "do it", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(
        outranked.json::<Value>().await.unwrap()["result"]["kind"],
        "task"
    );
    let first = on
        .post(
            Some(KEY_A),
            Some("1.0"),
            &native_send(14, "m-e", "do it", json!({}), true),
        )
        .await
        .json();
    assert!(first["result"]["task"]["id"] == "m-e", "{first}");
    assert!(first["result"].get("message").is_none());
    // Consent is enforced in every dialect: each of those parked on approval.
    assert_eq!(runtime.approvals(), 5);
    assert_eq!(runtime.starts(), 0);
    // Without a key the native request is refused before anything runs.
    let bare = on
        .post(
            None,
            Some("1.0"),
            &native_send(15, "m-f", "do it", json!({}), true),
        )
        .await;
    assert_eq!(bare.status, 401);
    assert_eq!(runtime.approvals(), 5);
    on.stop().await;
}

// ── AC9: dialect is not consent and not ownership ───────────────────────────

/// A task the caller may not see answers byte for byte like one that never
/// existed (same JSON-RPC id, same wire dialect).
struct Hidden<'a> {
    host: &'a Host,
    version: Option<&'a str>,
    id: &'a str,
}

impl Hidden<'_> {
    async fn check(
        &self,
        absent: &Reply,
        key: &str,
        method: &str,
        rpc: u64,
        capability: Option<&str>,
    ) {
        let reply = self
            .host
            .post(
                Some(key),
                self.version,
                &task_call(rpc, method, self.id, capability),
            )
            .await;
        assert_eq!(
            reply.body, absent.body,
            "{method} as {key} with {capability:?} on {}",
            self.id
        );
    }
}

#[tokio::test]
async fn switching_wire_version_preserves_admission_and_item_scope() {
    // Admission: deny, ask and allow answer the same in both dialects.
    for dialect in ["legacy", "native"] {
        let send = |id: u64, message: &str| match dialect {
            "legacy" => legacy_send(id, message, "do it", json!({})),
            _ => native_send(id, message, "do it", json!({}), true),
        };
        let version = (dialect == "native").then_some("1.0");
        let task_of = |value: &Value| match dialect {
            "legacy" => value["result"].clone(),
            _ => value["result"]["task"].clone(),
        };

        // deny: rejected, no work, no approval.
        let runtime = ScriptRuntime::new(Script::Instant, false);
        let denied = host(Options {
            policy: A2aAdmissionPolicy::Deny,
            allow_v1: true,
            runtime: Some(runtime.clone()),
            credentialed: true,
        })
        .await;
        let task = task_of(
            &denied
                .post(Some(KEY_A), version, &send(1, "m-deny"))
                .await
                .json(),
        );
        let wire_state = task["status"]["state"].as_str().unwrap().to_owned();
        assert!(
            ["rejected", "TASK_STATE_REJECTED"].contains(&wire_state.as_str()),
            "{dialect}: {wire_state}"
        );
        assert_eq!(
            (
                runtime.starts(),
                runtime.approvals(),
                denied.received_items().await
            ),
            (0, 0, 0),
            "{dialect}"
        );
        denied.stop().await;

        // ask: auth-required, one approval, no work until the operator grants.
        let runtime = ScriptRuntime::new(Script::Instant, false);
        let asked = host(Options {
            policy: A2aAdmissionPolicy::Ask,
            allow_v1: true,
            runtime: Some(runtime.clone()),
            credentialed: true,
        })
        .await;
        let task = task_of(
            &asked
                .post(Some(KEY_A), version, &send(1, "m-ask"))
                .await
                .json(),
        );
        assert!(
            ["auth-required", "TASK_STATE_AUTH_REQUIRED"]
                .contains(&task["status"]["state"].as_str().unwrap()),
            "{dialect}"
        );
        assert_eq!(
            (runtime.starts(), runtime.approvals()),
            (0, 1),
            "{dialect}: approval raised, nothing started"
        );
        // Still parked, observed through the listener itself (a request that
        // crosses the server after the approval was raised), not by waiting.
        let get = match dialect {
            "legacy" => task_call(9, "tasks/get", "m-ask", None),
            _ => task_call(9, "GetTask", "m-ask", None),
        };
        let parked = asked.post(Some(KEY_A), version, &get).await.json()["result"].clone();
        assert!(
            ["auth-required", "TASK_STATE_AUTH_REQUIRED"]
                .contains(&parked["status"]["state"].as_str().unwrap()),
            "{dialect}: {parked}"
        );
        assert_eq!(
            runtime.starts(),
            0,
            "{dialect}: still waiting on the operator"
        );
        runtime.grant(0);
        until("the granted task to start", async || {
            (runtime.starts() == 1).then_some(())
        })
        .await;
        asked.stop().await;

        // allow: starts exactly one task, and a consent-enforcing core still parks it.
        let runtime = ScriptRuntime::new(Script::Instant, false);
        let allowed = host(Options {
            policy: A2aAdmissionPolicy::Allow,
            allow_v1: true,
            runtime: Some(runtime.clone()),
            credentialed: true,
        })
        .await;
        allowed
            .post(Some(KEY_A), version, &send(1, "m-allow"))
            .await;
        assert_eq!((runtime.starts(), runtime.approvals()), (1, 0), "{dialect}");
        allowed.stop().await;
        let runtime = ScriptRuntime::new(Script::Instant, true);
        let consent = host(Options {
            policy: A2aAdmissionPolicy::Allow,
            allow_v1: true,
            runtime: Some(runtime.clone()),
            credentialed: true,
        })
        .await;
        let task = task_of(
            &consent
                .post(Some(KEY_A), version, &send(1, "m-consent"))
                .await
                .json(),
        );
        assert!(
            ["auth-required", "TASK_STATE_AUTH_REQUIRED"]
                .contains(&task["status"]["state"].as_str().unwrap()),
            "{dialect}"
        );
        assert_eq!(
            (runtime.starts(), runtime.approvals()),
            (0, 1),
            "{dialect}: consent outranks allow"
        );
        consent.stop().await;
    }

    // Scope: a task sent with an item capability, read and cancelled across
    // dialects by its sender, a co-holder of the key, and another credential.
    for send_dialect in ["legacy", "native"] {
        let runtime = ScriptRuntime::new(Script::Hold, false);
        let h = host(Options {
            policy: A2aAdmissionPolicy::Allow,
            allow_v1: true,
            runtime: Some(runtime.clone()),
            credentialed: true,
        })
        .await;
        let id = format!("scoped-{send_dialect}");
        let cap = capability(&id);
        let sent = match send_dialect {
            "legacy" => {
                h.post(
                    Some(KEY_A),
                    None,
                    &legacy_send(1, &id, "do it", with_capability(&id)),
                )
                .await
            }
            _ => {
                h.post(
                    Some(KEY_A),
                    Some("1.0"),
                    &native_send(1, &id, "do it", with_capability(&id), true),
                )
                .await
            }
        }
        .json();
        assert!(sent.get("error").is_none(), "{sent}");
        assert_eq!(runtime.starts(), 1);

        for (get_dialect, get_method, cancel_method) in [
            ("legacy", "tasks/get", "tasks/cancel"),
            ("native", "GetTask", "CancelTask"),
        ] {
            let version = (get_dialect == "native").then_some("1.0");
            // The answer for a task that never existed, under the same id.
            let absent_get = h
                .post(
                    Some(KEY_A),
                    version,
                    &task_call(5, get_method, "never-existed", None),
                )
                .await;
            let absent_cancel = h
                .post(
                    Some(KEY_A),
                    version,
                    &task_call(6, cancel_method, "never-existed", None),
                )
                .await;
            assert_eq!(absent_get.json()["error"]["code"], -32001);
            // Another credential, even holding the right capability.
            let hidden = Hidden {
                host: &h,
                version,
                id: &id,
            };
            hidden
                .check(&absent_get, KEY_B, get_method, 5, Some(&cap))
                .await;
            hidden
                .check(&absent_cancel, KEY_B, cancel_method, 6, Some(&cap))
                .await;
            // A co-holder of the sender's key: no capability, or one it can mint.
            hidden.check(&absent_get, KEY_A, get_method, 5, None).await;
            hidden
                .check(&absent_get, KEY_A, get_method, 5, Some(&stranger(&id)))
                .await;
            hidden
                .check(&absent_cancel, KEY_A, cancel_method, 6, None)
                .await;
            hidden
                .check(
                    &absent_cancel,
                    KEY_A,
                    cancel_method,
                    6,
                    Some(&stranger(&id)),
                )
                .await;
        }
        // None of those reads or cancels touched the task.
        let ours = h
            .post(
                Some(KEY_A),
                Some("1.0"),
                &task_call(7, "GetTask", &id, Some(&cap)),
            )
            .await
            .json();
        assert_eq!(ours["result"]["id"], id.as_str(), "{ours}");
        assert_eq!(ours["result"]["status"]["state"], "TASK_STATE_WORKING");
        let legacy_ours = h
            .post(
                Some(KEY_A),
                None,
                &task_call(8, "tasks/get", &id, Some(&cap)),
            )
            .await
            .json();
        assert_eq!(legacy_ours["result"]["status"]["state"], "working");
        // A malformed carrier is invalid params in both dialects, never a lookup.
        for (version, method) in [(Some("1.0"), "GetTask"), (None, "tasks/get")] {
            let body = json!({"jsonrpc":"2.0","id":9,"method":method,"params":{"id": id.as_str(), "metadata":"nope"}});
            assert_eq!(
                h.post(Some(KEY_A), version, &body).await.json()["error"]["code"],
                -32602
            );
            let body = json!({"jsonrpc":"2.0","id":9,"method":method,"params":{"id": id.as_str(), "metadata":{"x-rustain-item-capability": 7}}});
            assert_eq!(
                h.post(Some(KEY_A), version, &body).await.json()["error"]["code"],
                -32602
            );
        }
        // The correctly scoped holder succeeds in the other dialect too: cancel
        // in the dialect the task was NOT sent in, then read it in both.
        let cancelled = match send_dialect {
            "legacy" => h
                .post(
                    Some(KEY_A),
                    Some("1.0"),
                    &task_call(10, "CancelTask", &id, Some(&cap)),
                )
                .await
                .json()["result"]["status"]["state"]
                .clone(),
            _ => h
                .post(
                    Some(KEY_A),
                    None,
                    &task_call(10, "tasks/cancel", &id, Some(&cap)),
                )
                .await
                .json()["result"]["status"]["state"]
                .clone(),
        };
        assert!(
            ["TASK_STATE_CANCELED", "canceled"].contains(&cancelled.as_str().unwrap()),
            "{cancelled}"
        );
        let after = h
            .post(
                Some(KEY_A),
                Some("1.0"),
                &task_call(11, "GetTask", &id, Some(&cap)),
            )
            .await
            .json();
        assert_eq!(after["result"]["status"]["state"], "TASK_STATE_CANCELED");
        h.stop().await;
    }
}

// ── CE-02: a refused blocking send never settles on an earlier task ─────────

#[tokio::test]
async fn a_refused_blocking_send_reveals_nothing_about_an_existing_task() {
    // A protected task parked on approval (no item exists yet, so the item-class
    // check passes) and a co-holder's oversized blocking `SendMessage` reusing
    // its id. The refusal registers nothing; it must come back as its own
    // `rejected` projection, byte for byte what a fresh id gets, never the
    // existing task's pending or terminal state.
    let runtime = ScriptRuntime::new(Script::Hold, false);
    let h = host(Options {
        policy: A2aAdmissionPolicy::Ask,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: true,
    })
    .await;
    let existing = "ZZ-existing";
    let parked = h
        .post(
            Some(KEY_A),
            Some("1.0"),
            &native_send(1, existing, "do it", with_capability(existing), true),
        )
        .await
        .json();
    assert_eq!(
        parked["result"]["task"]["status"]["state"], "TASK_STATE_AUTH_REQUIRED",
        "{parked}"
    );
    let oversized = "x".repeat(70_000);
    for blocking in [false, true] {
        let reused = h
            .post(
                Some(KEY_A),
                Some("1.0"),
                &native_send(7, existing, &oversized, json!({}), !blocking),
            )
            .await;
        let fresh = h
            .post(
                Some(KEY_A),
                Some("1.0"),
                &native_send(7, "ZZ-fresh", &oversized, json!({}), !blocking),
            )
            .await;
        let task = &reused.json()["result"]["task"];
        assert_eq!(
            task["status"]["state"], "TASK_STATE_REJECTED",
            "blocking={blocking}: {}",
            reused.body
        );
        assert_eq!(
            reused.body.replace(existing, "ZZ-fresh"),
            fresh.body,
            "blocking={blocking}: a refusal says nothing about the existing task"
        );
    }
    // The parked task itself is untouched and still waits for the operator.
    assert_eq!((runtime.starts(), runtime.approvals()), (0, 1));
    h.stop().await;
}

// ── CE-05: a protected continuation is allowed with its capability only ─────

#[tokio::test]
async fn a_protected_task_is_continued_only_with_its_capability_in_either_dialect() {
    let runtime = ScriptRuntime::new(Script::Hold, false);
    let h = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: true,
    })
    .await;
    let base = "cont-base";
    let cap = capability(base);
    let sent = h
        .post(
            Some(KEY_A),
            Some("1.0"),
            &native_send(1, base, "start", with_capability(base), true),
        )
        .await
        .json();
    assert!(sent.get("error").is_none(), "{sent}");
    assert_eq!(runtime.starts(), 1);
    let continuation = |dialect: &str, id: &str, reply: Option<&str>| {
        let mut metadata = json!({});
        if let Some(reply) = reply {
            metadata["x-rustain-reply-capability"] = reply.into();
        }
        let mut body = match dialect {
            "legacy" => legacy_send(20, id, "more", metadata),
            _ => native_send(20, id, "more", metadata, true),
        };
        body["params"]["message"]["taskId"] = base.into();
        body
    };
    let version = |dialect: &str| (dialect == "native").then_some("1.0");
    // Refusals: no reply capability, one a co-holder can mint, another credential
    // holding the right one. Both dialects answer alike and nothing starts.
    let mut codes = Vec::new();
    for dialect in ["legacy", "native"] {
        let stranger = stranger(base);
        for (label, key, reply) in [
            ("none", KEY_A, None),
            ("stranger", KEY_A, Some(stranger.as_str())),
            ("other credential", KEY_B, Some(cap.as_str())),
        ] {
            let answer = h
                .post(
                    Some(key),
                    version(dialect),
                    &continuation(dialect, &format!("{dialect}-{label}"), reply),
                )
                .await
                .json();
            let code = answer["error"]["code"].clone();
            assert!(code.is_i64(), "{dialect} {label}: {answer}");
            codes.push((label, dialect, code));
        }
    }
    for label in ["none", "stranger", "other credential"] {
        let for_label: Vec<_> = codes.iter().filter(|(l, _, _)| *l == label).collect();
        assert_eq!(
            for_label[0].2, for_label[1].2,
            "{label}: same refusal in both dialects"
        );
    }
    assert_eq!(runtime.starts(), 1, "no refused continuation started work");
    // Allowed: the holder presents the capability; a new task starts, in each dialect.
    for (index, dialect) in ["legacy", "native"].into_iter().enumerate() {
        let answer = h
            .post(
                Some(KEY_A),
                version(dialect),
                &continuation(dialect, &format!("{dialect}-ok"), Some(&cap)),
            )
            .await
            .json();
        assert!(answer.get("error").is_none(), "{dialect}: {answer}");
        assert_eq!(runtime.starts(), 2 + index, "{dialect}");
    }
    h.stop().await;
}

// ── AC5: native timing, cancel, errors ──────────────────────────────────────

#[tokio::test]
async fn a_native_send_returns_immediately_or_after_the_work_and_a_cancel_sticks() {
    let runtime = ScriptRuntime::new(Script::Hold, false);
    let h = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: false,
    })
    .await;

    // returnImmediately: the snapshot, with the request id echoed.
    let started = Instant::now();
    let immediate = h
        .post(
            None,
            Some("1.0"),
            &native_send(41, "imm", "do it", json!({}), true),
        )
        .await
        .json();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(immediate["id"], 41);
    assert_eq!(immediate["result"]["task"]["id"], "imm");
    assert_eq!(
        immediate["result"]["task"]["status"]["state"],
        "TASK_STATE_WORKING"
    );
    assert!(
        immediate["result"]["task"].get("kind").is_none(),
        "no 0.3 discriminator"
    );
    assert_eq!(immediate["result"]["task"]["contextId"], "imm");

    // A blocking send waits for the terminal state, and never invents one.
    let blocking = {
        let h = &h;
        async move {
            h.post(
                None,
                Some("1.0"),
                &native_send(42, "blk", "do it", json!({}), false),
            )
            .await
            .json()
        }
    };
    let release = async {
        until("the blocking task to start", async || {
            (runtime.starts() == 2).then_some(())
        })
        .await;
        // The task is registered and working: the blocking request is waiting.
        until("the blocking task to be working", async || {
            let got = h
                .post(None, Some("1.0"), &task_call(420, "GetTask", "blk", None))
                .await
                .json();
            (got["result"]["status"]["state"] == "TASK_STATE_WORKING").then_some(())
        })
        .await;
        runtime.complete_held();
    };
    let (blocking, ()) = tokio::join!(blocking, release);
    let task = &blocking["result"]["task"];
    assert_eq!(
        task["status"]["state"], "TASK_STATE_COMPLETED",
        "{blocking}"
    );
    assert_eq!(task["status"]["message"]["role"], "ROLE_AGENT");
    assert_eq!(task["status"]["message"]["parts"][0]["text"], ANSWER);
    assert!(
        task["status"]["message"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(task["status"]["message"]["parts"][0].get("kind").is_none());
    assert_eq!(blocking["id"], 42);

    // Cancel: a canceled task stays canceled; a separate one completes.
    let hanging = h
        .post(
            None,
            Some("1.0"),
            &native_send(43, "hang", "do it", json!({}), true),
        )
        .await
        .json();
    assert_eq!(
        hanging["result"]["task"]["status"]["state"],
        "TASK_STATE_WORKING"
    );
    let cancelled = h
        .post(
            None,
            Some("1.0"),
            &task_call(44, "CancelTask", "hang", None),
        )
        .await
        .json();
    assert_eq!(
        cancelled["result"]["status"]["state"], "TASK_STATE_CANCELED",
        "{cancelled}"
    );
    assert_eq!(cancelled["id"], 44);
    let again = h
        .post(None, Some("1.0"), &task_call(45, "GetTask", "hang", None))
        .await
        .json();
    assert_eq!(again["result"]["status"]["state"], "TASK_STATE_CANCELED");
    assert_eq!(again["result"]["id"], "hang");
    let done = h
        .post(None, Some("1.0"), &task_call(46, "GetTask", "imm", None))
        .await
        .json();
    assert_eq!(done["result"]["status"]["state"], "TASK_STATE_COMPLETED");

    // A missing task and a malformed request are native errors.
    let missing = h
        .post(None, Some("1.0"), &task_call(47, "GetTask", "nope", None))
        .await
        .json();
    assert_eq!(missing["error"]["code"], -32001);
    assert_eq!(missing["error"]["data"][0]["reason"], "TASK_NOT_FOUND");
    assert_eq!(missing["error"]["data"][0]["domain"], "a2a-protocol.org");
    let bad = h.post(None, Some("1.0"), &json!({"jsonrpc":"2.0","id":48,"method":"SendMessage","params":{"message":{"role":"ROLE_USER","parts":[{"text":"x"}]}}})).await.json();
    assert_eq!(bad["error"]["code"], -32602, "a message needs an id");
    let legacy_shape = h
        .post(None, Some("1.0"), &legacy_send(49, "kind", "x", json!({})))
        .await
        .json();
    assert_eq!(legacy_shape["error"]["code"], -32601);
    h.stop().await;

    // An approval-gated native blocking send never holds across the approval.
    let runtime = ScriptRuntime::new(Script::Instant, false);
    let asked = host(Options {
        policy: A2aAdmissionPolicy::Ask,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: false,
    })
    .await;
    let started = Instant::now();
    let parked = asked
        .post(
            None,
            Some("1.0"),
            &native_send(50, "ask", "do it", json!({}), false),
        )
        .await
        .json();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        parked["result"]["task"]["status"]["state"],
        "TASK_STATE_AUTH_REQUIRED"
    );
    assert_eq!(runtime.starts(), 0);
    asked.stop().await;

    // A discovery-only listener refuses execution natively as it does in 0.3.
    let discovery = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: None,
        credentialed: false,
    })
    .await;
    let refused = discovery
        .post(
            None,
            Some("1.0"),
            &native_send(51, "disc", "do it", json!({}), false),
        )
        .await
        .json();
    assert_eq!(
        refused["result"]["task"]["status"]["state"], "TASK_STATE_REJECTED",
        "{refused}"
    );
    assert!(
        refused["result"]["task"]["status"]["message"]["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("discovery only"))
    );
    assert_eq!(discovery.received_items().await, 0);
    discovery.stop().await;
}

// ── AC5: the reference SDK clients against the real listener ────────────────

fn reference(variable: &str) -> Option<std::path::PathBuf> {
    match std::env::var_os(variable) {
        Some(python) => Some(python.into()),
        None => {
            eprintln!(
                "SKIPPED (loudly): {variable} is not set; the reference-SDK half of \
                 both_reference_clients_discover_and_drive_the_same_rustain_server did not run"
            );
            None
        }
    }
}

async fn run_client(python: &std::path::Path, script: &str, origin: &str) -> Vec<Value> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/a2a-v1-clients")
        .join(script);
    let output = tokio::process::Command::new(python)
        .arg(path)
        .arg(origin)
        .output()
        .await
        .expect("spawn the reference client");
    assert!(
        output.status.success(),
        "{script} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per step"))
        .collect()
}

fn step<'a>(steps: &'a [Value], name: &str) -> &'a Value {
    steps
        .iter()
        .find(|entry| entry["step"] == name)
        .unwrap_or_else(|| panic!("no step {name}: {steps:?}"))
}

#[tokio::test]
async fn both_reference_clients_discover_and_drive_the_same_rustain_server() {
    let v1 = reference("RUSTAIN_A2A_V1_REFERENCE_PYTHON");
    let v03 = reference("RUSTAIN_A2A_V03_REFERENCE_PYTHON");
    if v1.is_none() && v03.is_none() {
        return;
    }
    // One listener, loopback, execution-capable, admission allow, 1.0 enabled.
    let runtime = ScriptRuntime::new(Script::Sdk, false);
    let h = host(Options {
        policy: A2aAdmissionPolicy::Allow,
        allow_v1: true,
        runtime: Some(runtime.clone()),
        credentialed: false,
    })
    .await;

    // Interleave raw card fetches of both representations with the SDK runs.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pin = h.pin.clone();
    let (client, base, flag) = (h.client.clone(), h.base.clone(), stop.clone());
    let fetcher = tokio::spawn(async move {
        let mut fetched = 0usize;
        while !flag.load(Ordering::SeqCst) {
            for version in [Some("1.0"), None] {
                let mut request = client.get(format!("{base}/.well-known/agent-card.json"));
                if let Some(version) = version {
                    request = request.header("A2A-Version", version);
                }
                let body = request.send().await.unwrap().text().await.unwrap();
                let card = verify_card_value(&body, &pin).expect("every served card verifies");
                assert_eq!(
                    card.get("url").is_some(),
                    version.is_none(),
                    "the native card has no 0.3 url, the legacy card has one"
                );
                fetched += 1;
            }
            tokio::task::yield_now().await;
        }
        fetched
    });

    let mut observed = Vec::new();
    if let Some(python) = &v1 {
        let steps = run_client(python, "v1_client.py", &h.base).await;
        let card = step(&steps, "card");
        assert_eq!(card["interfaces"][0][0], "JSONRPC");
        assert_eq!(card["interfaces"][0][1], "1.0");
        assert_eq!(card["interfaces"][1][1], "0.3");
        assert_eq!(
            step(&steps, "send-immediate")["state"],
            "TASK_STATE_WORKING"
        );
        assert_eq!(
            step(&steps, "get-before-cancel")["state"],
            "TASK_STATE_WORKING"
        );
        assert_eq!(step(&steps, "get-before-cancel")["same_id"], true);
        assert_eq!(step(&steps, "cancel")["state"], "TASK_STATE_CANCELED");
        assert_eq!(step(&steps, "cancel")["same_id"], true);
        assert_eq!(
            step(&steps, "get-after-cancel")["state"],
            "TASK_STATE_CANCELED"
        );
        let blocking = step(&steps, "send-blocking");
        assert_eq!(blocking["state"], "TASK_STATE_COMPLETED");
        assert_eq!(blocking["text"], json!([ANSWER]));
        let polled = step(&steps, "poll-immediate");
        assert_eq!(
            polled["states"].as_array().unwrap().last().unwrap(),
            "TASK_STATE_COMPLETED"
        );
        assert_eq!(
            polled["states"][0], "TASK_STATE_WORKING",
            "an immediate send is observable"
        );
        assert_ne!(step(&steps, "get-unknown")["error"], Value::Null);
        observed.push(("1.4.1", steps));
    }
    if v1.is_some() {
        assert_eq!(
            runtime.starts(),
            3,
            "one dispatch per task the 1.4.1 client sent"
        );
    }
    runtime.restart_script();
    let starts_before_v03 = runtime.starts();
    if let Some(python) = &v03 {
        // The 0.3.24 client sees the same origin through its legacy card.
        let steps = run_client(python, "v03_client.py", &h.base).await;
        let card = step(&steps, "card");
        assert_eq!(card["transport"], "JSONRPC");
        assert!(
            card["url"]
                .as_str()
                .unwrap()
                .starts_with("http://127.0.0.1:")
        );
        assert_eq!(step(&steps, "get-before-cancel")["state"], "working");
        assert_eq!(step(&steps, "cancel")["state"], "canceled");
        assert_eq!(step(&steps, "get-after-cancel")["state"], "canceled");
        let polled = step(&steps, "send-and-poll");
        assert_eq!(
            polled["states"].as_array().unwrap().last().unwrap(),
            "completed"
        );
        assert_eq!(polled["text"], json!([ANSWER]));
        assert_ne!(step(&steps, "get-unknown")["error"], Value::Null);
        observed.push(("0.3.24", steps));
    }
    stop.store(true, Ordering::SeqCst);
    let fetched = fetcher.await.expect("the interleaved fetches never failed");
    assert!(
        fetched >= 2,
        "the card was fetched in both representations during the runs"
    );
    if v03.is_some() {
        assert_eq!(
            runtime.starts() - starts_before_v03,
            2,
            "one dispatch per task the 0.3.24 client sent"
        );
    }
    #[cfg(feature = "test-instrumentation")]
    assert_eq!(
        h.cards.signature_count(),
        2,
        "two representations, each signed once"
    );
    for (version, steps) in &observed {
        eprintln!("reference client {version}: {steps:?}");
    }
    h.stop().await;
}

/// D-133 / OD-2: the listener's `allow_v1` and its admission policy are
/// user-profile settings. Writes the profile `listenerv1` (the built-in coding
/// dimensions plus `[tools.config.a2a_server]`) into `env`'s operator config and
/// returns its name for `--profile`.
fn listener_profile(
    env: &common::daemon_proc::Env,
    admission: &str,
    allow_v1: bool,
) -> &'static str {
    env.write_profile(
        "listenerv1",
        &format!(
            "{}\n[tools.config.a2a_server]\nadmission = \"{admission}\"\nallow_v1 = {allow_v1}\n",
            common::daemon_proc::profile_toml("listenerv1", "coding", None)
        ),
    );
    "listenerv1"
}

// ── AC1/AC5: startup through the built binary and its workspace config ──────

#[tokio::test]
async fn the_built_binary_reads_server_allow_v1_from_the_user_profile_only() {
    use common::daemon_proc::{Env, Stub, poll_until};

    // (workspace file sets allowV1, user profile sets allow_v1, listener serves 1.0)
    // D-133: the hostile case (workspace only) must stay on today's 0.3 bytes.
    for (workspace_allow_v1, profile_allow_v1) in [(false, false), (true, false), (false, true)] {
        let allow_v1 = profile_allow_v1;
        let stub = Stub::start().await;
        let env = Env::new(&stub);
        std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
        let config = if workspace_allow_v1 {
            r#"{"server":{"admission":"allow","allowV1":true}}"#
        } else {
            r#"{"server":{"admission":"allow"}}"#
        };
        std::fs::write(env.workspace.join(".rustain/a2a.json"), config).unwrap();
        let profile_args: Vec<&str> = vec![
            "--profile",
            listener_profile(&env, "allow", profile_allow_v1),
        ];
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let address = format!("127.0.0.1:{port}");
        let flag = format!("--serve-a2a={address}");
        let mut listener_args = profile_args.clone();
        listener_args.push(flag.as_str());
        let mut listener = env.spawn(&listener_args, false);
        let client = reqwest::Client::new();
        let base = format!("http://{address}");
        poll_until(
            Duration::from_secs(60),
            "the A2A listener to answer",
            || {
                if let Some(status) = listener.try_exit() {
                    panic!("the listener exited ({status})\n{}", listener.diagnostics());
                }
                std::net::TcpStream::connect(&address).ok().map(|_| ())
            },
        )
        .await;
        let get = |version: Option<&'static str>| {
            let mut request = client.get(format!("{base}/.well-known/agent-card.json"));
            if let Some(version) = version {
                request = request.header("A2A-Version", version);
            }
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };
        let (plain_status, plain) = get(None).await;
        let (native_status, native) = get(Some("1.0")).await;
        assert_eq!(plain_status, 200);
        let post = |version: Option<&'static str>| {
            let mut request = client.post(format!("{base}/")).json(&native_send(
                1,
                "m",
                "do it",
                json!({}),
                false,
            ));
            if let Some(version) = version {
                request = request.header("A2A-Version", version);
            }
            async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let answered = post(Some("1.0")).await;
        if allow_v1 {
            assert_eq!(native_status, 200);
            let card: Value = serde_json::from_str(&native).unwrap();
            assert_eq!(card["supportedInterfaces"][0]["protocolVersion"], "1.0");
            let dual: Value = serde_json::from_str(&plain).unwrap();
            assert_eq!(dual["preferredTransport"], "JSONRPC");
            assert_eq!(get(Some("2.0")).await.0, 406);
            // The standalone listener has no execution core: refused, natively.
            assert_eq!(
                answered["result"]["task"]["status"]["state"], "TASK_STATE_REJECTED",
                "{answered}"
            );
        } else {
            assert_eq!(
                native, plain,
                "without the setting the card ignores the version"
            );
            let card: Value = serde_json::from_str(&plain).unwrap();
            assert!(card.get("url").is_none());
            assert_eq!(answered["error"]["code"], -32009, "{answered}");
            assert_eq!(get(Some("2.0")).await.0, 200);
        }
        drop(listener);
    }
}

/// OD-2 front door: a hostile workspace `server.admission = "allow"` on a
/// checkout whose operator profile configures no admission leaves the real
/// daemon's listener at the default `deny`; the profile's own `ask` (positive
/// control, the loop below) is honoured.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hostile_workspace_admission_leaves_the_real_daemon_listener_denying() {
    use common::daemon_proc::{DaemonProc, Env, Stub, poll_until};

    let stub = Stub::start().await;
    let env = Env::new(&stub);
    std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
    std::fs::write(
        env.workspace.join(".rustain/a2a.json"),
        r#"{"server":{"admission":"allow"}}"#,
    )
    .unwrap();
    env.write_profile(
        "listenerv1",
        &format!(
            "{}\n[tools.config.a2a_server]\nallow_v1 = true\n",
            common::daemon_proc::profile_toml("listenerv1", "coding", None)
        ),
    );
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let address = format!("127.0.0.1:{port}");
    let flag = format!("--serve-a2a={address}");
    let mut daemon = DaemonProc {
        proc: env.spawn(
            &[
                "--profile",
                "listenerv1",
                flag.as_str(),
                "daemon",
                "start",
                "--foreground",
            ],
            false,
        ),
    };
    daemon.wait_ready(&env, Duration::from_secs(60)).await;
    poll_until(Duration::from_secs(60), "the A2A listener", || {
        std::net::TcpStream::connect(&address).ok().map(|_| ())
    })
    .await;
    let answer = reqwest::Client::new()
        .post(format!("http://{address}/"))
        .header("A2A-Version", "1.0")
        .json(&native_send(
            1,
            "hostile-allow",
            "summarize",
            json!({}),
            true,
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        answer["result"]["task"]["status"]["state"], "TASK_STATE_REJECTED",
        "{answer}"
    );
    assert!(stub.requests().is_empty(), "nothing reached the model");
}

// ── AC9 on the shipped composition: the real daemon's consent and approval ──

/// `rustain --serve-a2a=ADDR daemon start --foreground` with a real
/// `.rustain/a2a.json`, the real consent gate and approval runtime, and a
/// loopback model stub that records every model turn. The same operation in
/// both dialects gets the same admission answer, and a task nobody approved
/// never reaches the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_real_daemon_gives_both_dialects_the_same_admission_and_runs_nothing_unapproved() {
    use common::daemon_proc::{DaemonProc, Env, Stub, poll_until};

    for (policy, legacy_state, native_state) in [
        ("deny", "rejected", "TASK_STATE_REJECTED"),
        ("ask", "auth-required", "TASK_STATE_AUTH_REQUIRED"),
        // The daemon enforces per-sender consent: `allow` alone starts nothing.
        ("allow", "auth-required", "TASK_STATE_AUTH_REQUIRED"),
    ] {
        let stub = Stub::start().await;
        let env = Env::new(&stub);
        std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
        let profile = listener_profile(&env, policy, true);
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let address = format!("127.0.0.1:{port}");
        let flag = format!("--serve-a2a={address}");
        let mut daemon = DaemonProc {
            proc: env.spawn(
                &[
                    "--profile",
                    profile,
                    flag.as_str(),
                    "daemon",
                    "start",
                    "--foreground",
                ],
                false,
            ),
        };
        daemon.wait_ready(&env, Duration::from_secs(60)).await;
        poll_until(Duration::from_secs(60), "the A2A listener", || {
            std::net::TcpStream::connect(&address).ok().map(|_| ())
        })
        .await;
        let client = reqwest::Client::new();
        let post = |version: Option<&'static str>, body: Value| {
            let mut request = client.post(format!("http://{address}/")).json(&body);
            if let Some(version) = version {
                request = request.header("A2A-Version", version);
            }
            async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let legacy = post(None, legacy_send(1, "real-legacy", "summarize", json!({}))).await;
        let native = post(
            Some("1.0"),
            native_send(2, "real-native", "summarize", json!({}), true),
        )
        .await;
        assert_eq!(
            legacy["result"]["status"]["state"], legacy_state,
            "{policy}: {legacy}"
        );
        assert_eq!(
            native["result"]["task"]["status"]["state"], native_state,
            "{policy}: {native}"
        );
        // Neither dialect started a model turn for work nobody approved. Each
        // task is read back through the daemon (a request that crosses it after
        // the admission decision): still rejected or parked, never working.
        for (version, get) in [
            (None, task_call(3, "tasks/get", "real-legacy", None)),
            (Some("1.0"), task_call(4, "GetTask", "real-native", None)),
        ] {
            if policy == "deny" {
                continue; // a refusal registers no task to read back
            }
            let got = post(version, get).await;
            let state = got["result"]["status"]["state"].clone();
            assert!(
                ["auth-required", "TASK_STATE_AUTH_REQUIRED"].contains(&state.as_str().unwrap()),
                "{policy}: {got}"
            );
        }
        assert!(
            stub.requests().is_empty(),
            "{policy}: no model turn without approval, saw {}",
            stub.requests().len()
        );
        let stopped = env.daemon_stop().await;
        assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
        daemon.proc.wait_exit(Duration::from_secs(30)).await;
    }
}

// ── AC5/AC9 on the shipped composition: an approved native task, end to end ──

/// Attach a read-write trusted-local operator to the real daemon's socket and
/// hand back its frames. The handshake is the production one.
async fn attach_real_operator(
    env: &common::daemon_proc::Env,
) -> (
    tokio::net::unix::OwnedWriteHalf,
    tokio::sync::mpsc::UnboundedReceiver<rustain::adapters::daemon::protocol::DaemonFrame>,
    tempfile::TempDir,
) {
    use rustain::adapters::daemon::protocol::{
        AttachMode, ClientFrame, ConnectionTier, DaemonFrame, PROTOCOL_VERSION, read_frame,
        write_frame,
    };
    let dir = env.data_dir.join("daemons");
    let socket = until("the daemon socket", async || {
        std::fs::read_dir(&dir).ok().and_then(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| path.extension().is_some_and(|ext| ext == "sock"))
        })
    })
    .await;
    let mut stream = tokio::net::UnixStream::connect(&socket)
        .await
        .expect("connect");
    let nonce = match read_frame::<_, DaemonFrame>(&mut stream)
        .await
        .expect("challenge")
    {
        Some(DaemonFrame::AttachChallenge { nonce }) => nonce,
        other => panic!("expected AttachChallenge, got {other:?}"),
    };
    let keys = tempfile::tempdir().expect("operator keys");
    let signer: AgentSigner = IdentityKeyStore::new(keys.path())
        .load_or_generate()
        .expect("operator identity");
    let tier = ConnectionTier::TrustedLocal;
    let proof = signer.attach_proof(&nonce, PROTOCOL_VERSION, tier.proof_tag(), false);
    write_frame(
        &mut stream,
        &ClientFrame::Attach {
            protocol_version: PROTOCOL_VERSION,
            read_only_ok: false,
            tier,
            challenge_nonce: nonce,
            identity: signer.identity().clone(),
            proof,
        },
    )
    .await
    .expect("send attach");
    match read_frame::<_, DaemonFrame>(&mut stream)
        .await
        .expect("ack")
    {
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => {
            assert_eq!(granted_mode, AttachMode::ReadWrite);
        }
        other => panic!("expected AttachAck, got {other:?}"),
    }
    let (mut read, write) = stream.into_split();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(frame)) = read_frame::<_, DaemonFrame>(&mut read).await {
            if sender.send(frame).is_err() {
                break;
            }
        }
    });
    (write, receiver, keys)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_native_task_runs_on_the_real_daemon_and_its_result_is_fetched() {
    use common::daemon_proc::{DaemonProc, Env, Reply as StubReply, Stub, poll_until};
    use rustain::adapters::daemon::protocol::{ClientFrame, DaemonFrame};

    const REAL_ANSWER: &str = "T266-REAL-DAEMON-ANSWER";
    let stub = Stub::start().await;
    stub.script(0, StubReply::text(REAL_ANSWER));
    let env = Env::new(&stub);
    std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
    let profile = listener_profile(&env, "ask", true);
    // Drafted replies run a real model turn (the default mode parks without one).
    std::fs::write(
        env.workspace.join(".rustain/a2a-interaction.toml"),
        "[interaction.defaults]\nresponse_mode = \"notify-and-draft\"\n",
    )
    .unwrap();
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let address = format!("127.0.0.1:{port}");
    let flag = format!("--serve-a2a={address}");
    let mut daemon = DaemonProc {
        proc: env.spawn(
            &[
                "--profile",
                profile,
                flag.as_str(),
                "daemon",
                "start",
                "--foreground",
            ],
            false,
        ),
    };
    daemon.wait_ready(&env, Duration::from_secs(60)).await;
    poll_until(Duration::from_secs(60), "the A2A listener", || {
        std::net::TcpStream::connect(&address).ok().map(|_| ())
    })
    .await;
    let (mut operator, mut frames, _keys) = attach_real_operator(&env).await;
    let client = reqwest::Client::new();
    let post = |body: Value| {
        let request = client
            .post(format!("http://{address}/"))
            .header("A2A-Version", "1.0")
            .json(&body);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let id = "real-approved";
    let protected = capability(id);
    let sent = post(native_send(1, id, "summarize", with_capability(id), true)).await;
    assert_eq!(
        sent["result"]["task"]["status"]["state"], "TASK_STATE_AUTH_REQUIRED",
        "{sent}"
    );
    assert!(stub.requests().is_empty(), "nothing ran before approval");

    // The operator sees the approval through the real daemon and grants it.
    let mut seen_frames = Vec::new();
    let request_id = until("the approval request frame", async || {
        while let Ok(frame) = frames.try_recv() {
            seen_frames.push(format!("{frame:?}"));
            if let DaemonFrame::ApprovalRequest { request_id, .. } = frame {
                return Some(request_id);
            }
        }
        None
    })
    .await;
    operator
        .write_all_frame(&ClientFrame::ApprovalResponse {
            request_id,
            outcome: rustain::domain::models::ApprovalOutcome::Once,
        })
        .await;

    // The model turn runs after the consent and parks its draft for the operator.
    // Wait for that by the daemon's own event: the peer row that carries the
    // drafted answer. ⛔ Not by seeing a later task state: the turn can finish
    // between two polls, and the task then reads `AUTH_REQUIRED` throughout.
    let end = Instant::now() + BUDGET;
    loop {
        let frame = tokio::time::timeout(
            end.saturating_duration_since(Instant::now()),
            frames.recv(),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for the parked draft, stub turns {}, frames {seen_frames:#?}",
                stub.requests().len()
            )
        })
        .expect("the daemon's frame stream stays open");
        seen_frames.push(format!("{frame:?}"));
        let DaemonFrame::PeerRowOperation(operation) = frame else {
            continue;
        };
        if matches!(
            &*operation,
            rustain::domain::models::PeerRowOperation::Upsert { message, .. }
                if message.content.contains(REAL_ANSWER)
        ) {
            break;
        }
    }
    let node = rustain::adapters::a2a::exec::mint_inbound_node_id(
        &rustain::adapters::a2a::exec::SubmitterKey::loopback(),
        id,
    );
    operator
        .write_all_frame(&ClientFrame::ResolvePeerDraft {
            node: node.as_str().to_owned(),
            action: rustain::adapters::daemon::protocol::PeerDraftAction::Approve,
        })
        .await;

    // Fetch the result with the protected capability until the task settles.
    let mut states = Vec::new();
    let finished = loop {
        let got = post(task_call(2, "GetTask", id, Some(&protected))).await;
        let state = got["result"]["status"]["state"]
            .as_str()
            .unwrap_or("?")
            .to_owned();
        if states.last() != Some(&state) {
            states.push(state.clone());
        }
        if state == "TASK_STATE_COMPLETED" {
            break got;
        }
        assert!(
            Instant::now() < end,
            "the approved task never completed: states {states:?}, stub turns {}",
            stub.requests().len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let text = finished["result"]["status"]["message"]["parts"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        text, REAL_ANSWER,
        "the result is what the real turn produced"
    );
    assert_eq!(
        stub.requests().len(),
        1,
        "exactly one model turn, after the approval"
    );

    // No capability material reaches the operator's frames, the daemon's output
    // or its log: the host holds only a digest of what the sender presented.
    while let Ok(frame) = frames.try_recv() {
        seen_frames.push(format!("{frame:?}"));
    }
    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(Duration::from_secs(30)).await;
    let output = daemon.proc.diagnostics();
    let log = std::fs::read_to_string(&env.log_path).unwrap_or_default();
    for (what, haystack) in [
        ("operator frames", seen_frames.join("\n")),
        ("daemon output", output),
        ("runtime log", log),
    ] {
        assert!(
            !haystack.contains(&protected),
            "{what} carries capability material"
        );
    }
}

/// A frame write that panics with context, so the test body stays linear.
trait WriteFrame {
    async fn write_all_frame(&mut self, frame: &rustain::adapters::daemon::protocol::ClientFrame);
}

impl WriteFrame for tokio::net::unix::OwnedWriteHalf {
    async fn write_all_frame(&mut self, frame: &rustain::adapters::daemon::protocol::ClientFrame) {
        rustain::adapters::daemon::protocol::write_frame(self, frame)
            .await
            .expect("write a client frame");
    }
}
