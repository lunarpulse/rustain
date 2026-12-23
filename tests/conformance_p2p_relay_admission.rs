//! Story 26.1 — `rustain relay serve` carries only paired agents (FR197).
//!
//! # Front door, and the bypasses these keystones must not take
//!
//! Every relay here is the **actual CLI child**: `rustain relay serve` from
//! `CARGO_BIN_EXE_rustain`, with production TLS (operator-supplied PEM files).
//! Membership is changed only with the actual `rustain peer add` (on a PTY, as
//! an operator does) and `rustain peer revoke` run in the admission workspace.
//! Forbidden bypasses: `test_utils::run_relay_server`, an inline `ServerConfig`,
//! `spawn_relay` alone, a direct QUIC path, a direct call to the access hook.
//!
//! # Hosts
//!
//! HQ and the stranger are real `rustain` hosts (workspace, data dir, identity
//! key made by the binary, `peer invite`, `peer add`, `peer ping`). The server
//! is the product's own receiving stack (`IrohPeerTransport` +
//! `IrohPeerIngress` + the verified-frame handler) in this process, bound with
//! `bind_without_direct_paths`: it has **no IP transport**, so the only network
//! path to it is the relay and a "relayed" verdict is a fact, not a race against
//! loopback hole-punching. That is the closest honest stand-in for the story's
//! "two isolated host networks" in this container (no network namespaces here,
//! RR-261-6); a real `daemon start` host was tried and does not answer a ping
//! without its consent plumbing, which is another story's seam.
//!
//! # A reference client in addition, never instead
//!
//! `iroh_relay::client::ClientBuilder` (the supported relay client) connects
//! with the same endpoint keys the CLI hosts use, so a denial is observed as the
//! decoded handshake frame (Task 0b: `ServerDeniesAuth`, reason
//! `relay admission refused`), not inferred from a ping timeout.

// Platform assumptions, stated: `--admission-workspace` is Linux-only (ownership,
// mode and POSIX-ACL checks), so this target is too; the relay-build opt-in
// witness and the open-mode controls elsewhere stay portable. The unreadable-
// roster case needs an unprivileged account and fails loudly under root.
#![cfg(all(
    target_os = "linux",
    feature = "relay-server",
    feature = "p2p-test-utils"
))]

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::FromRawFd as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine as _;
use rustain::adapters::iroh::{IrohPeerIngress, IrohPeerTransport};
use rustain::adapters::rap::{VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler};
use rustain::adapters::relay_config::load_workspace_relay_config;
use rustain::domain::models::{AgentId, AgentMessage, PeerId, PeerTicket};
use rustain::domain::ports::{
    AgentMessageBus, PeerAddress, PeerDeliveryRecord, PeerInteractionRecorder, PeerTransport as _,
    RelationshipDeliveryPolicy, TransportRefusalRecord,
};
use rustain::domain::services::peer_reach_filter::describe_reach;
use rustain::infrastructure::subagent::{LocalMessageBus, NodeTree};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(60);
const DENIAL: &str = "relay admission refused";

// ── a console that stdout and stderr both feed ──────────────────────────────

#[derive(Default)]
struct Console {
    lines: Mutex<Vec<String>>,
    changed: Condvar,
}

impl Console {
    fn push(&self, line: String) {
        self.lines.lock().unwrap().push(line);
        self.changed.notify_all();
    }

    fn snapshot(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// Block until `found` returns something, on the condvar, never on a sleep.
    fn wait_for<T>(
        &self,
        timeout: Duration,
        mut found: impl FnMut(&[String]) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut lines = self.lines.lock().unwrap();
        loop {
            if let Some(value) = found(&lines) {
                return Some(value);
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            lines = self.changed.wait_timeout(lines, remaining).unwrap().0;
        }
    }
}

fn pump(pipe: impl std::io::Read + Send + 'static, console: Arc<Console>) {
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            console.push(line);
        }
    });
}

// ── hosts driven through the real binary ────────────────────────────────────

struct Output {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustain")
}

/// Run a command to completion under a hard deadline.
fn finish(mut child: Child, deadline: Duration) -> Output {
    let out_console = Arc::new(Console::default());
    let err_console = Arc::new(Console::default());
    pump(child.stdout.take().unwrap(), out_console.clone());
    pump(child.stderr.take().unwrap(), err_console.clone());
    let end = Instant::now() + deadline;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the command did not finish in {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    // The pipes close with the child; let the pump threads drain.
    let join = |console: &Console| {
        let _ = console.wait_for(Duration::from_millis(300), |_| None::<()>);
        console.snapshot().join("\n")
    };
    Output {
        status,
        stdout: join(&out_console),
        stderr: join(&err_console),
    }
}

fn open_pty() -> (std::fs::File, std::fs::File) {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: `openpty` fills two fresh descriptors, checked below.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(result, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: both descriptors are fresh and owned here.
    unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::fs::File::from_raw_fd(slave),
        )
    }
}

fn mode(path: &Path, bits: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).expect("chmod");
}

/// One rustain host: its own workspace (cwd), its own data dir and identity.
struct Cli {
    workspace: tempfile::TempDir,
    data: tempfile::TempDir,
}

impl Cli {
    fn new() -> Self {
        // A canonical path: the relay refuses a root with a symlink on it, and
        // some platforms' temp dirs are aliases.
        let temp = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let workspace = tempfile::Builder::new()
            .tempdir_in(temp)
            .expect("workspace");
        let home = std::env::var("HOME").expect("HOME");
        let data = tempfile::tempdir_in(home).expect("data dir");
        std::fs::write(data.path().join("config.toml"), "").expect("config.toml");
        Self { workspace, data }
    }

    fn ws(&self) -> &Path {
        self.workspace.path()
    }

    /// An admission root an operator would provision: owner-only root, a
    /// `.rustain` that no other account can write.
    fn provisioned() -> Self {
        let cli = Self::new();
        let state = cli.ws().join(".rustain");
        std::fs::create_dir_all(&state).expect("state dir");
        mode(&state, 0o755);
        cli
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(bin());
        command
            .args(args)
            .current_dir(self.ws())
            .env("RUSTAIN_DATA_DIR", self.data.path())
            .env("RUSTAIN_CONFIG_DIR", self.data.path())
            .env("RUSTAIN_LOG_PATH", self.data.path().join("rustain.log"))
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let child = self
            .command(args)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn rustain");
        finish(child, DEADLINE)
    }

    /// `peer add` as an operator runs it: stdin is a terminal, the confirm card
    /// is answered `y`.
    fn peer_add(&self, alias: &str, ticket: &str, extra: &[&str]) -> Output {
        let (mut master, slave) = open_pty();
        let mut args = vec!["peer", "add", alias, ticket];
        args.extend_from_slice(extra);
        let child = self
            .command(&args)
            .stdin(Stdio::from(slave))
            .spawn()
            .expect("spawn peer add");
        master.write_all(b"y\n").expect("answer the confirm card");
        let out = finish(child, DEADLINE);
        drop(master);
        out
    }

    fn ticket(&self) -> String {
        let out = self.run(&["peer", "invite"]);
        assert!(out.status.success(), "peer invite: {}", out.stderr);
        out.stdout
            .lines()
            .find(|line| line.starts_with("rustain-peer1."))
            .expect("the invite prints a ticket")
            .trim()
            .to_owned()
    }

    /// The endpoint secret the binary generated for this host, read the way a
    /// reference client needs it. A disposable test identity, never recorded.
    fn secret(&self) -> [u8; 32] {
        let _ = self.ticket();
        let der = std::fs::read(self.data.path().join("peer-identity.pkcs8.der"))
            .expect("the identity key the binary made");
        use ed25519_dalek::pkcs8::DecodePrivateKey as _;
        ed25519_dalek::SigningKey::from_pkcs8_der(&der)
            .expect("pkcs8 key")
            .to_bytes()
    }

    fn use_relay(&self, url: &str) {
        let dir = self.ws().join(".rustain");
        std::fs::create_dir_all(&dir).expect("state dir");
        std::fs::write(
            dir.join("relay.json"),
            serde_json::json!({ "mode": "configured", "relays": [url] }).to_string(),
        )
        .expect("relay.json");
    }

    fn roster(&self) -> PathBuf {
        self.ws().join(".rustain").join("p2p.json")
    }
}

fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn base64_key(seed: u8) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(signing_key(seed).verifying_key().to_bytes())
}

fn ticket_for(seed: u8, addresses: Vec<Vec<u8>>) -> String {
    PeerTicket::mint(
        &signing_key(seed),
        addresses,
        chrono::Utc::now().timestamp() + 3_600,
        None,
    )
    .expect("mint")
    .encode()
    .expect("encode")
}

fn peer_id_of_ticket(blob: &str) -> String {
    PeerTicket::decode(blob, chrono::Utc::now().timestamp())
        .expect("decode")
        .peer_id()
        .expect("peer id")
        .as_str()
        .to_owned()
}

fn peer_id_of_seed(seed: u8) -> String {
    PeerId::from_public_key(&signing_key(seed).verifying_key().to_bytes())
        .expect("peer id")
        .as_str()
        .to_owned()
}

fn peer_id_of_secret(secret: [u8; 32]) -> String {
    let key = ed25519_dalek::SigningKey::from_bytes(&secret);
    PeerId::from_public_key(&key.verifying_key().to_bytes())
        .expect("peer id")
        .as_str()
        .to_owned()
}

// ── the relay: the actual CLI child, production TLS ─────────────────────────

struct Certs {
    _dir: tempfile::TempDir,
    cert: PathBuf,
    key: PathBuf,
}

fn certs() -> Certs {
    let dir = tempfile::tempdir().expect("tls dir");
    let pair =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .expect("self-signed certificate");
    let cert = dir.path().join("relay.crt");
    let key = dir.path().join("relay.key");
    std::fs::write(&cert, pair.cert.pem()).expect("cert");
    std::fs::write(&key, pair.signing_key.serialize_pem()).expect("key");
    Certs {
        _dir: dir,
        cert,
        key,
    }
}

#[derive(Clone, Copy)]
enum Choice<'a> {
    Admission(&'a Path),
    Open,
    Neither,
    Both(&'a Path),
}

struct RelaySpec<'a> {
    choice: Choice<'a>,
    http_https: Option<(u16, u16)>,
    cwd: Option<&'a Path>,
    extra_env: Vec<(&'static str, String)>,
}

impl<'a> RelaySpec<'a> {
    fn new(choice: Choice<'a>) -> Self {
        Self {
            choice,
            http_https: None,
            cwd: None,
            extra_env: Vec::new(),
        }
    }
}

struct RelayChild {
    child: Child,
    console: Arc<Console>,
    url: String,
    http_port: u16,
    https_port: u16,
    /// Console lines printed before the relay was ready.
    ready_lines: usize,
    _logs: tempfile::TempDir,
}

fn relay_args(certs: &Certs, spec: &RelaySpec<'_>) -> Vec<String> {
    let (http, https) = spec
        .http_https
        .map_or(("0".to_owned(), "0".to_owned()), |(a, b)| {
            (a.to_string(), b.to_string())
        });
    let mut args: Vec<String> = [
        "relay",
        "serve",
        "--http-addr",
        &format!("127.0.0.1:{http}"),
        "--https-addr",
        &format!("127.0.0.1:{https}"),
        "--quic-addr",
        "127.0.0.1:0",
        "--hostname",
        "127.0.0.1",
        "--cert",
        certs.cert.to_str().unwrap(),
        "--key",
        certs.key.to_str().unwrap(),
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    match spec.choice {
        Choice::Admission(root) => {
            args.push("--admission-workspace".to_owned());
            args.push(root.to_str().unwrap().to_owned());
        }
        Choice::Open => args.push("--open".to_owned()),
        Choice::Neither => {}
        Choice::Both(root) => {
            args.push("--open".to_owned());
            args.push("--admission-workspace".to_owned());
            args.push(root.to_str().unwrap().to_owned());
        }
    }
    args
}

fn relay_command(certs: &Certs, spec: &RelaySpec<'_>, logs: &Path) -> Command {
    let mut command = Command::new(bin());
    command
        .args(relay_args(certs, spec))
        .env("RUSTAIN_DATA_DIR", logs)
        .env("RUSTAIN_CONFIG_DIR", logs)
        .env("RUSTAIN_LOG_PATH", logs.join("relay.log"))
        // Upstream diagnostics at their loudest. They go to the log file, and the
        // console assertions below prove none of it reaches the operator.
        .env("RUST_LOG", "trace")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = spec.cwd {
        command.current_dir(cwd);
    }
    for (name, value) in &spec.extra_env {
        command.env(name, value);
    }
    command
}

fn logs_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(std::env::var("HOME").expect("HOME")).expect("log dir");
    std::fs::write(dir.path().join("config.toml"), "").expect("config.toml");
    dir
}

impl RelayChild {
    /// Start the relay and wait for its ready block, or return what it printed
    /// and how it exited.
    fn try_spawn(certs: &Certs, spec: &RelaySpec<'_>) -> Result<Self, (Option<i32>, Vec<String>)> {
        let logs = logs_dir();
        let mut child = relay_command(certs, spec, logs.path())
            .spawn()
            .expect("spawn relay");
        let console = Arc::new(Console::default());
        pump(child.stdout.take().unwrap(), console.clone());
        pump(child.stderr.take().unwrap(), console.clone());
        let end = Instant::now() + DEADLINE;
        loop {
            let ready = console.wait_for(Duration::from_millis(50), |lines| {
                lines
                    .iter()
                    .position(|line| line.starts_with("relayed is kept, queued or recoverable"))
            });
            if let Some(index) = ready {
                let lines = console.snapshot();
                let field = |label: &str| -> String {
                    lines
                        .iter()
                        .find(|line| line.trim_start().starts_with(label))
                        .unwrap_or_else(|| panic!("no {label} line in {lines:#?}"))
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned()
                };
                let port = |label: &str| -> u16 {
                    field(label).rsplit(':').next().unwrap().parse().unwrap()
                };
                return Ok(Self {
                    url: field("url"),
                    http_port: port("http"),
                    https_port: port("https"),
                    ready_lines: index + 1,
                    console,
                    child,
                    _logs: logs,
                });
            }
            if let Some(status) = child.try_wait().expect("try_wait") {
                // Let the pumps flush what it printed before it died.
                let _ = console.wait_for(Duration::from_millis(300), |_| None::<()>);
                return Err((status.code(), console.snapshot()));
            }
            assert!(Instant::now() < end, "the relay never became ready");
        }
    }

    fn spawn(certs: &Certs, spec: &RelaySpec<'_>) -> Self {
        Self::try_spawn(certs, spec).unwrap_or_else(|(code, lines)| {
            panic!("the relay did not start (exit {code:?}): {lines:#?}")
        })
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }

    /// Everything the relay printed after its ready block.
    fn after_ready(&self) -> Vec<String> {
        self.console.snapshot().split_off(self.ready_lines)
    }

    fn refusals(&self) -> Vec<String> {
        self.after_ready()
            .into_iter()
            .filter(|line| line.starts_with(DENIAL))
            .collect()
    }

    /// Wait for a refusal detail naming `peer_id` with `class`.
    fn wait_refusal(&self, peer_id: &str, class: &str) -> bool {
        let want = format!("{DENIAL}: {peer_id} ({class})");
        let ready = self.ready_lines;
        self.console
            .wait_for(DEADLINE, |lines| {
                lines[ready..].contains(&want).then_some(())
            })
            .is_some()
    }

    /// SIGINT, the operator's Ctrl-C, and wait for the graceful exit.
    fn stop(&mut self) {
        // SAFETY: signalling our own live child.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGINT);
        }
        let end = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().expect("try_wait").is_none() {
            assert!(Instant::now() < end, "the relay ignored Ctrl-C");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for RelayChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ── the reference client ────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum Probe {
    Connected,
    Denied(String),
    Failed(String),
}

async fn probe(url: &str, secret: [u8; 32], token: Option<&str>) -> Probe {
    use iroh_relay::client::{ClientBuilder, ConnectError};
    use iroh_relay::protos::handshake::Error as HandshakeError;
    let tls = iroh_relay::tls::CaTlsConfig::insecure_skip_verify()
        .client_config(iroh_relay::tls::default_provider())
        .expect("client tls config");
    let mut builder = ClientBuilder::new(
        url.parse::<iroh::RelayUrl>().expect("relay url"),
        iroh::SecretKey::from_bytes(&secret),
        iroh::dns::DnsResolver::new(),
    )
    .tls_client_config(tls);
    if let Some(token) = token {
        builder = builder.auth_token(token);
    }
    match tokio::time::timeout(DEADLINE, builder.connect()).await {
        Err(_) => Probe::Failed("timed out".to_owned()),
        Ok(Ok(client)) => {
            drop(client);
            Probe::Connected
        }
        Ok(Err(ConnectError::Handshake { source, .. })) => match source {
            HandshakeError::ServerDeniedAuth { reason, .. } => Probe::Denied(reason),
            other => Probe::Failed(format!("{other}")),
        },
        Ok(Err(other)) => Probe::Failed(format!("{other}")),
    }
}

fn denied() -> Probe {
    Probe::Denied(DENIAL.to_owned())
}

// ── the server host: the product's receiving stack, relay-only ──────────────

#[derive(Default)]
struct AcceptingConsumer {
    bodies: tokio::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl VerifiedPeerConsumer for AcceptingConsumer {
    async fn consent(
        &self,
        _recipient: &AgentId,
        _content: &AgentMessage,
        _peer_id: &PeerId,
    ) -> Result<VerifiedPeerConsent, String> {
        Ok(VerifiedPeerConsent::Accept)
    }

    async fn ingest(
        &self,
        _recipient: &AgentId,
        content: AgentMessage,
        _peer_id: &PeerId,
    ) -> Result<(), String> {
        self.bodies.lock().await.push(content.content);
        Ok(())
    }
}

#[derive(Default)]
struct QuietRecorder;

#[async_trait]
impl PeerInteractionRecorder for QuietRecorder {
    async fn record_peer_delivery(&self, _record: PeerDeliveryRecord) -> Result<(), String> {
        Ok(())
    }

    async fn record_transport_refusal(
        &self,
        _record: TransportRefusalRecord,
    ) -> Result<(), String> {
        Ok(())
    }
}

struct Server {
    transport: Arc<IrohPeerTransport>,
    consumer: Arc<AcceptingConsumer>,
    shutdown: CancellationToken,
    running: Option<tokio::task::JoinHandle<()>>,
    /// The relay-only bundle a ticket for this server carries.
    relay_only: PeerAddress,
    _workspace: tempfile::TempDir,
}

fn relay_only(address: &PeerAddress) -> PeerAddress {
    let mut document: serde_json::Value =
        serde_json::from_slice(address.as_bytes()).expect("bundle decodes");
    let relays: Vec<serde_json::Value> = document["addrs"]
        .as_array()
        .expect("addrs")
        .iter()
        .filter(|entry| entry.get("Relay").is_some())
        .cloned()
        .collect();
    assert!(!relays.is_empty(), "the address must name the relay");
    document["addrs"] = serde_json::Value::Array(relays);
    PeerAddress::from_bytes(document.to_string().into_bytes()).expect("relay-only bundle")
}

async fn await_relay_address(transport: &IrohPeerTransport) -> PeerAddress {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let watcher = transport.republish_address_on_change(cancel.clone(), move |address| {
        let _ = tx.send(address);
    });
    tokio::pin!(watcher);
    let deadline = tokio::time::sleep(DEADLINE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut watcher => panic!("the address watcher ended before a relay was established"),
            () = &mut deadline => panic!("no relay address within {DEADLINE:?}: the relay did not admit this server"),
            received = rx.recv() => {
                let address = received.expect("watcher sink");
                if describe_reach(&address).iter().any(|row| row.starts_with("relay ")) {
                    cancel.cancel();
                    return address;
                }
            }
        }
    }
}

impl Server {
    /// Bind the server on `relay_url` and answer frames from `pinned` hosts.
    /// The relay must already pin this server's key, or this waits in vain.
    async fn start(seed: u8, relay_url: &str, pinned: &[(&str, String)]) -> Self {
        let workspace = tempfile::tempdir().expect("server workspace");
        let state = workspace.path().join(".rustain");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(
            state.join("relay.json"),
            serde_json::json!({ "mode": "configured", "relays": [relay_url] }).to_string(),
        )
        .expect("relay.json");
        let agents = pinned
            .iter()
            .map(|(alias, x)| format!(r#""{alias}":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}"#))
            .collect::<Vec<_>>()
            .join(",");
        std::fs::write(
            state.join("p2p.json"),
            format!(r#"{{"listen":true,"agents":{{{agents}}}}}"#),
        )
        .expect("allowlist");
        let relay_mode = load_workspace_relay_config(&state.join("relay.json")).mode();
        let transport = Arc::new(
            IrohPeerTransport::bind_without_direct_paths(
                signing_key(seed).to_bytes(),
                HashMap::new(),
                &relay_mode,
            )
            .await
            .expect("bind the server"),
        );
        let address = await_relay_address(&transport).await;
        let consumer = Arc::new(AcceptingConsumer::default());
        let (domain_tx, domain_rx) = mpsc::unbounded_channel();
        std::mem::forget(domain_rx);
        let node_tree = NodeTree::new();
        let bus = Arc::new(LocalMessageBus::new(
            node_tree.clone(),
            Arc::new(RelationshipDeliveryPolicy),
        )) as Arc<dyn AgentMessageBus>;
        let handler = Arc::new(VerifiedPeerFrameHandler::new(
            node_tree,
            Arc::new(ArcSwap::from_pointee(bus)),
            domain_tx,
            consumer.clone(),
            Arc::new(QuietRecorder),
        ));
        let ingress = Arc::new(
            IrohPeerIngress::with_now(
                transport.clone(),
                handler,
                workspace.path().to_path_buf(),
                || chrono::Utc::now().timestamp_millis(),
            )
            .expect("compose ingress"),
        );
        let shutdown = CancellationToken::new();
        let running = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let _ = ingress.run(shutdown).await;
            }
        });
        Self {
            transport,
            consumer,
            shutdown,
            running: Some(running),
            relay_only: relay_only(&address),
            _workspace: workspace,
        }
    }

    fn ticket(&self, seed: u8) -> String {
        ticket_for(seed, vec![self.relay_only.as_bytes().to_vec()])
    }

    async fn pings_received(&self) -> usize {
        self.consumer.bodies.lock().await.len()
    }

    async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(running) = self.running.take() {
            let _ = running.await;
        }
        let _ = self.transport.shutdown().await;
    }
}

// ── the three-host scene ────────────────────────────────────────────────────

const SERVER_SEED: u8 = 61;

struct Scene {
    certs: Certs,
    root: Cli,
    relay: RelayChild,
    hq: Cli,
    hq_ticket: String,
    third: Cli,
    third_ticket: String,
    server: Server,
}

impl Scene {
    /// Relay under an admission workspace, HQ and server pinned by the actual
    /// `peer add`, the third host configured but never admitted.
    async fn new() -> Self {
        let certs = certs();
        let root = Cli::provisioned();
        let relay = RelayChild::spawn(&certs, &RelaySpec::new(Choice::Admission(root.ws())));
        let hq = Cli::new();
        let third = Cli::new();
        let hq_ticket = hq.ticket();
        let third_ticket = third.ticket();

        let added = root.peer_add("hq", &hq_ticket, &[]);
        assert!(added.status.success(), "{}{}", added.stdout, added.stderr);
        let added = root.peer_add("server", &ticket_for(SERVER_SEED, Vec::new()), &[]);
        assert!(added.status.success(), "{}{}", added.stdout, added.stderr);

        let pinned = [
            (
                "hq",
                PeerTicket::decode(&hq_ticket, 0).unwrap().offered_key.x,
            ),
            (
                "third",
                PeerTicket::decode(&third_ticket, 0).unwrap().offered_key.x,
            ),
        ];
        let server = Server::start(SERVER_SEED, &relay.url, &pinned).await;
        let server_ticket = server.ticket(SERVER_SEED);
        for host in [&hq, &third] {
            host.use_relay(&relay.url);
            let added = host.peer_add("server", &server_ticket, &["--allow-local-addresses"]);
            assert!(added.status.success(), "{}{}", added.stdout, added.stderr);
        }
        Self {
            certs,
            root,
            relay,
            hq,
            hq_ticket,
            third,
            third_ticket,
            server,
        }
    }

    fn ping(&self, host: &Cli) -> Output {
        host.run(&["peer", "ping", "server"])
    }
}

fn assert_relayed_answer(out: &Output, relay_url: &str) {
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("— accepted."), "{}", out.stdout);
    let host = relay_url
        .trim_start_matches("https://")
        .trim_end_matches('/');
    assert!(
        out.stdout
            .contains(&format!("Carried through the relay {host}"))
            || out
                .stdout
                .contains(&format!("Carried through the relay https://{host}")),
        "the verdict must name this relay as the path: {}",
        out.stdout
    );
}

// ── AC2 ─────────────────────────────────────────────────────────────────────

/// AC2 (scene 7): two admitted hosts and one stranger, through the actual CLI.
///
/// Mutant M2: bypass the membership check and allow every endpoint. The
/// stranger's ping would be answered and the reference client connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_pinned_hosts_ping_through_relay_serve_and_a_third_is_refused() {
    let mut scene = Scene::new().await;

    // The relay says what it admits, and admitted the server (it registered).
    let ready = scene.relay.console.snapshot();
    assert!(
        ready
            .iter()
            .any(|line| line.contains("pinned endpoints only")),
        "{ready:#?}"
    );

    // HQ's ping is answered by the server, and says this relay carried it.
    let out = scene.ping(&scene.hq);
    assert_relayed_answer(&out, &scene.relay.url);
    assert_eq!(scene.server.pings_received().await, 1);
    assert!(
        scene.relay.refusals().is_empty(),
        "an admitted pair is never refused: {:#?}",
        scene.relay.refusals()
    );

    // The third host, pointed at exactly the same URL, gets no relayed answer.
    let third_id = peer_id_of_ticket(&scene.third_ticket);
    let out = scene.ping(&scene.third);
    assert!(!out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("— accepted."), "{}", out.stdout);
    assert_eq!(
        scene.server.pings_received().await,
        1,
        "nothing reached the server"
    );
    // ... and the relay names its authenticated identity and the refusal.
    assert!(
        scene.relay.wait_refusal(&third_id, "not-pinned"),
        "{:#?}",
        scene.relay.console.snapshot()
    );

    // A real protocol client observes a denied handshake, not a timeout; the
    // positive control is an admitted key on the same URL.
    let third_secret = scene.third.secret();
    assert_eq!(peer_id_of_secret(third_secret), third_id);
    assert_eq!(probe(&scene.relay.url, third_secret, None).await, denied());
    assert_eq!(
        probe(&scene.relay.url, scene.hq.secret(), None).await,
        Probe::Connected
    );

    // Admit that same endpoint: its next fresh connection succeeds, with no
    // other client credential.
    let added = scene.root.peer_add("third", &scene.third_ticket, &[]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);
    assert_eq!(
        probe(&scene.relay.url, third_secret, None).await,
        Probe::Connected
    );
    let out = scene.ping(&scene.third);
    assert_relayed_answer(&out, &scene.relay.url);
    assert_eq!(scene.server.pings_received().await, 2);

    scene.relay.stop();
    scene.server.stop().await;
}

// ── AC3 ─────────────────────────────────────────────────────────────────────

/// AC3: change pins without restarting. Mutant M3: capture the pin set once at
/// start and keep using it after removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_refuses_the_next_handshake_and_readmit_restores_ping() {
    let mut scene = Scene::new().await;
    let hq_id = peer_id_of_ticket(&scene.hq_ticket);
    let hq_secret = scene.hq.secret();

    let out = scene.ping(&scene.hq);
    assert_relayed_answer(&out, &scene.relay.url);

    // Revoke with the actual command, in the relay workspace.
    let revoked = scene.root.run(&["peer", "revoke", "hq"]);
    assert!(
        revoked.status.success(),
        "{}{}",
        revoked.stdout,
        revoked.stderr
    );

    // The next NEW connection after the command returned is refused ...
    assert_eq!(probe(&scene.relay.url, hq_secret, None).await, denied());
    let out = scene.ping(&scene.hq);
    assert!(!out.status.success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(scene.server.pings_received().await, 1);
    assert!(scene.relay.wait_refusal(&hq_id, "not-pinned"));
    // ... the same relay process stays ready, and another pinned endpoint can
    // still (re)connect.
    assert!(
        scene.relay.alive(),
        "a revoke must not restart or stop the relay"
    );
    let server_secret = signing_key(SERVER_SEED).to_bytes();
    assert_eq!(
        probe(&scene.relay.url, server_secret, None).await,
        Probe::Connected
    );
    // A different key presenting the revoked identity's alias as its credential
    // inherits nothing.
    let third_secret = scene.third.secret();
    assert_eq!(
        probe(&scene.relay.url, third_secret, Some("hq")).await,
        denied()
    );

    // Re-add the removed endpoint: a new relayed ping works again.
    let added = scene.root.peer_add("hq", &scene.hq_ticket, &[]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);
    let out = scene.ping(&scene.hq);
    assert_relayed_answer(&out, &scene.relay.url);
    assert_eq!(scene.server.pings_received().await, 2);

    // The pin survives a relay restart (same ports, same workspace).
    let (http, https) = (scene.relay.http_port, scene.relay.https_port);
    scene.relay.stop();
    let mut restarted = RelayChild::spawn(
        &scene.certs,
        &RelaySpec {
            http_https: Some((http, https)),
            ..RelaySpec::new(Choice::Admission(scene.root.ws()))
        },
    );
    assert_eq!(restarted.url, scene.relay.url);
    // The server re-registers with the restarted relay before HQ dials it.
    let held = tokio::time::timeout(
        DEADLINE,
        scene.server.transport.await_connected_home_relay(),
    )
    .await
    .expect("the server reconnects to the restarted relay");
    assert!(held.contains(&https.to_string()), "{held}");
    let out = scene.ping(&scene.hq);
    assert_relayed_answer(&out, &restarted.url);
    assert_eq!(scene.server.pings_received().await, 3);
    restarted.stop();
    scene.server.stop().await;
}

// ── AC4 ─────────────────────────────────────────────────────────────────────

fn replace_atomically(root: &Path, body: &str, bits: u32) {
    let state = root.join(".rustain");
    let temporary = state.join(".replacement.tmp");
    std::fs::write(&temporary, body).expect("temp roster");
    mode(&temporary, bits);
    std::fs::rename(&temporary, state.join("p2p.json")).expect("atomic replace");
}

/// Give `path` an extended access ACL (one named-user entry) through the same
/// attribute `setfacl` writes. Fails loudly where the filesystem refuses ACLs.
fn set_acl(path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    let entry = |tag: u16, perm: u16, id: u32| {
        let mut bytes = Vec::new();
        bytes.extend(tag.to_le_bytes());
        bytes.extend(perm.to_le_bytes());
        bytes.extend(id.to_le_bytes());
        bytes
    };
    let none = u32::MAX;
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01, 6, none),
        (0x02, 4, 12_345),
        (0x04, 4, none),
        (0x10, 4, none),
        (0x20, 4, none),
    ] {
        acl.extend(entry(tag, perm, id));
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated strings and a live buffer.
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    assert_eq!(
        result,
        0,
        "this filesystem refuses POSIX ACL attributes: {}",
        std::io::Error::last_os_error()
    );
}

fn valid_roster(seed: u8) -> String {
    format!(
        r#"{{"agents":{{"hq":{{"pinnedKey":{{"alg":"EdDSA","x":"{}"}}}}}}}}"#,
        base64_key(seed)
    )
}

/// One bounded-clock gap so each denial opens its own accounting window and its
/// detail line (with its reason class) is printed rather than counted.
async fn next_window() {
    tokio::time::sleep(Duration::from_millis(1_150)).await;
}

/// AC4: an unusable list grants nothing, and recovery needs a valid pin.
/// Mutants M4a (empty list unrestricted) and M4b (malformed unrestricted).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_missing_and_broken_lists_close_admission_until_repaired() {
    let certs = certs();
    let root = Cli::provisioned();
    let hq_seed = 91;
    let added = root.peer_add("hq", &ticket_for(hq_seed, Vec::new()), &[]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);

    // The relay's cwd is ANOTHER workspace holding a valid pin for the same
    // identity: the root is the operator's flag, never the working directory.
    let decoy = Cli::provisioned();
    std::fs::write(decoy.roster(), valid_roster(hq_seed)).expect("decoy roster");
    let mut relay = RelayChild::spawn(
        &certs,
        &RelaySpec {
            cwd: Some(decoy.ws()),
            ..RelaySpec::new(Choice::Admission(root.ws()))
        },
    );
    let hq = signing_key(hq_seed).to_bytes();
    let hq_id = peer_id_of_seed(hq_seed);
    let valid = valid_roster(hq_seed);

    // Positive control: the pinned identity is carried.
    assert_eq!(probe(&relay.url, hq, None).await, Probe::Connected);

    let oversized = format!("{valid}{}", " ".repeat(300 * 1024));
    let malformed = valid.replacen(r#""hq""#, r#""junk":{"nonsense":1},"hq""#, 1);
    type Breakage<'a> = (&'a str, Box<dyn Fn() + 'a>, &'a str);
    let cases: Vec<Breakage<'_>> = vec![
        (
            "an empty list",
            Box::new(|| replace_atomically(root.ws(), r#"{"agents":{}}"#, 0o644)),
            "empty",
        ),
        (
            "a valid pin plus a malformed entry",
            Box::new(|| replace_atomically(root.ws(), &malformed, 0o644)),
            "invalid",
        ),
        (
            "an oversized document",
            Box::new(|| replace_atomically(root.ws(), &oversized, 0o644)),
            "invalid",
        ),
        (
            "an unreadable file",
            Box::new(|| {
                replace_atomically(root.ws(), &valid, 0o000);
                assert!(
                    std::fs::read(root.roster()).is_err(),
                    "this runner can read a mode-000 file (privileged account): the \
                     unreadable-roster case needs an unprivileged one"
                );
            }),
            "unavailable",
        ),
        (
            "an array-shaped sibling entry beside a valid pin",
            Box::new(|| {
                replace_atomically(
                    root.ws(),
                    &valid.replacen(r#""hq""#, r#""junk":[],"hq""#, 1),
                    0o644,
                );
            }),
            "invalid",
        ),
        (
            "a removed file",
            Box::new(|| std::fs::remove_file(root.roster()).expect("remove")),
            "absent",
        ),
        (
            "an alias without a pin",
            Box::new(|| replace_atomically(root.ws(), r#"{"agents":{"hq":{}}}"#, 0o644)),
            "not-pinned",
        ),
    ];
    for (what, break_it, class) in cases {
        next_window().await;
        break_it();
        // Even the identity that was just carried is denied on a new connection.
        assert_eq!(probe(&relay.url, hq, None).await, denied(), "{what}");
        assert!(
            relay.wait_refusal(&hq_id, class),
            "{what} must read as `{class}`: {:#?}",
            relay.after_ready()
        );
        assert!(relay.alive(), "{what} must not stop the relay");
    }

    // Recovery needs a valid pin; nothing else restores admission.
    next_window().await;
    replace_atomically(root.ws(), &valid, 0o644);
    assert_eq!(probe(&relay.url, hq, None).await, Probe::Connected);
    // Another workspace's valid list grants nothing to a key the root never pinned.
    let other = 92;
    assert_eq!(
        probe(&relay.url, signing_key(other).to_bytes(), None).await,
        denied()
    );
    relay.stop();
}

// ── AC5 ─────────────────────────────────────────────────────────────────────

/// AC5: only the relay operator controls membership. Mutant M5: follow a
/// replacement roster symlink to the untrusted file.
///
/// ⚠ One OS account runs this suite, so "another principal can write it" is
/// expressed through the mode bits and the symlinks the ownership check gates,
/// and the foreign-owner branch is covered by the pure policy test in
/// `relay_admission` (RR-261-7).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreign_pins_headers_and_redirected_rosters_cannot_grant_relay_access() {
    let certs = certs();
    let root = Cli::provisioned();
    let operator_pin = 81;
    let stranger = 82;
    let added = root.peer_add("hq", &ticket_for(operator_pin, Vec::new()), &[]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);

    // An untrusted project that pins the stranger, with its own roster.
    let untrusted = Cli::provisioned();
    std::fs::write(untrusted.roster(), valid_roster(stranger)).expect("untrusted roster");
    mode(&untrusted.roster(), 0o644);

    let mut relay = RelayChild::spawn(&certs, &RelaySpec::new(Choice::Admission(root.ws())));
    let operator = signing_key(operator_pin).to_bytes();
    let stranger_key = signing_key(stranger).to_bytes();

    // Control: a correctly protected, READ-ONLY roster and state directory are
    // read, and carry the operator's pin only.
    mode(&root.roster(), 0o444);
    mode(&root.ws().join(".rustain"), 0o555);
    assert_eq!(probe(&relay.url, operator, None).await, Probe::Connected);
    assert_eq!(probe(&relay.url, stranger_key, None).await, denied());
    mode(&root.ws().join(".rustain"), 0o755);
    mode(&root.roster(), 0o600);

    // The untrusted project changing its own files, or claiming the operator's
    // identity in request metadata, grants nothing.
    std::fs::write(untrusted.roster(), valid_roster(stranger)).expect("rewrite");
    let claimed = peer_id_of_seed(operator_pin);
    for token in [claimed.as_str(), "hq", "Bearer hq"] {
        assert_eq!(
            probe(&relay.url, stranger_key, Some(token)).await,
            denied(),
            "a claimed identity in request metadata ({token}) is not an identity"
        );
    }

    // A replacement roster that is a symlink to the untrusted file cannot admit
    // the stranger, and cannot keep admitting the operator either.
    let roster = root.roster();
    std::fs::remove_file(&roster).expect("remove");
    symlink(untrusted.roster(), &roster).expect("symlink");
    assert_eq!(probe(&relay.url, stranger_key, None).await, denied());
    assert_eq!(probe(&relay.url, operator, None).await, denied());
    std::fs::remove_file(&roster).expect("remove link");

    // A state directory redirected to the untrusted project is the same.
    let state = root.ws().join(".rustain");
    let parked = root.ws().join("parked-state");
    std::fs::rename(&state, &parked).expect("park");
    symlink(untrusted.ws().join(".rustain"), &state).expect("link state");
    assert_eq!(probe(&relay.url, stranger_key, None).await, denied());
    std::fs::remove_file(&state).expect("remove state link");
    std::fs::rename(&parked, &state).expect("restore");

    // An unsafe (group- or other-writable) roster or directory cannot admit.
    replace_atomically(root.ws(), &valid_roster(operator_pin), 0o664);
    assert_eq!(probe(&relay.url, operator, None).await, denied());
    replace_atomically(root.ws(), &valid_roster(operator_pin), 0o644);
    assert_eq!(probe(&relay.url, operator, None).await, Probe::Connected);
    mode(&state, 0o775);
    assert_eq!(probe(&relay.url, operator, None).await, denied());
    mode(&state, 0o755);
    assert_eq!(probe(&relay.url, operator, None).await, Probe::Connected);

    // An extended POSIX ACL on the roster says nothing its mode bits can vouch
    // for: it admits nobody, and the operator is told `acl`.
    next_window().await;
    set_acl(&root.roster());
    assert_eq!(probe(&relay.url, operator, None).await, denied());
    assert!(
        relay.wait_refusal(&peer_id_of_seed(operator_pin), "acl"),
        "{:#?}",
        relay.after_ready()
    );
    replace_atomically(root.ws(), &valid_roster(operator_pin), 0o644);
    assert_eq!(probe(&relay.url, operator, None).await, Probe::Connected);
    relay.stop();

    // An invalid root is refused BEFORE the relay is ready: writable by others,
    // a symlink, missing, or not absolute.
    let unsafe_root = Cli::provisioned();
    mode(unsafe_root.ws(), 0o777);
    let link_target = Cli::provisioned();
    let link = tempfile::tempdir().expect("link dir");
    let link_path = link.path().join("root-link");
    symlink(link_target.ws(), &link_path).expect("root link");
    let missing = unsafe_root.ws().join("no-such-root");
    for (what, path) in [
        ("a root writable by others", unsafe_root.ws().to_path_buf()),
        ("a symlinked root", link_path),
        ("a missing root", missing),
    ] {
        let (code, lines) =
            RelayChild::try_spawn(&certs, &RelaySpec::new(Choice::Admission(&path)))
                .err()
                .unwrap_or_else(|| panic!("{what} must be refused before ready"));
        assert_ne!(code, Some(0), "{what}: {lines:#?}");
        let printed = lines.join("\n");
        assert!(!printed.contains("relay listening"), "{what}: {printed}");
        assert!(
            printed.contains("--admission-workspace") && printed.contains("Nothing was started"),
            "{what}: {printed}"
        );
    }
    mode(unsafe_root.ws(), 0o700);
}

// ── AC6 ─────────────────────────────────────────────────────────────────────

/// AC6: refusals are useful under load. Counts, one-per-window details, no
/// secrets, no flood, and the client is always refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusal_bursts_are_counted_without_secret_or_per_identity_log_flood() {
    let certs = certs();
    let root = Cli::provisioned();
    let pinned = 71;
    let added = root.peer_add("hq", &ticket_for(pinned, Vec::new()), &[]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);
    let mut relay = RelayChild::spawn(&certs, &RelaySpec::new(Choice::Admission(root.ws())));

    // Quiet-window control: a relay that has refused nothing prints nothing.
    assert_eq!(
        probe(&relay.url, signing_key(pinned).to_bytes(), None).await,
        Probe::Connected
    );
    assert!(relay.after_ready().is_empty(), "{:#?}", relay.after_ready());

    // One stranger: the first refusal is visible at once at normal verbosity.
    const HEADER_SENTINEL: &str = "TICKET-SENTINEL-9c1d";
    let first = 100u8;
    assert_eq!(
        probe(
            &relay.url,
            signing_key(first).to_bytes(),
            Some(HEADER_SENTINEL)
        )
        .await,
        denied()
    );
    assert!(
        relay.wait_refusal(&peer_id_of_seed(first), "not-pinned"),
        "{:#?}",
        relay.after_ready()
    );

    // A burst of different strangers: every one is told no, even when its line
    // is suppressed.
    let burst = 40u8;
    let started = Instant::now();
    for seed in 101..101 + burst {
        assert_eq!(
            probe(
                &relay.url,
                signing_key(seed).to_bytes(),
                Some(HEADER_SENTINEL)
            )
            .await,
            denied(),
            "the client is refused whatever the log budget is"
        );
    }
    let elapsed = started.elapsed();

    // Accounting: every refusal is a detail line or counted in a summary, and
    // the summary arrives after the last attempt without another connection.
    let total = 1 + u64::from(burst);
    let accounted = |lines: &[String]| -> Option<(u64, u64, u64)> {
        let (mut details, mut summaries, mut sum) = (0u64, 0u64, 0u64);
        for line in lines {
            if line.ends_with("(not-pinned)") {
                details += 1;
            } else if let Some(count) = line
                .strip_prefix(&format!("{DENIAL}: "))
                .and_then(|rest| rest.strip_suffix(" more refused in the last second"))
            {
                summaries += 1;
                sum += count.parse::<u64>().expect("count");
            }
        }
        (details + sum == total).then_some((details, summaries, sum))
    };
    let ready = relay.ready_lines;
    let (details, summaries, suppressed) = relay
        .console
        .wait_for(DEADLINE, |lines| accounted(&lines[ready..]))
        .unwrap_or_else(|| {
            panic!(
                "refusals were not all accounted for: {:#?}",
                relay.after_ready()
            )
        });
    // Bounded by the clock, not by the number of identities.
    let windows = elapsed.as_secs() + 3;
    assert!(
        details >= 1 && details <= windows,
        "{details} details in {elapsed:?}"
    );
    assert!(summaries <= windows, "{summaries} summaries in {elapsed:?}");
    assert!(
        details < total,
        "per-identity flooding: {details} of {total}"
    );
    assert!(
        suppressed >= 1,
        "the burst must have been counted, not printed"
    );

    // The fixed message only: identity and class, no request or header text.
    for line in relay.after_ready() {
        assert!(line.starts_with(DENIAL), "unexpected console line: {line}");
        assert!(!line.contains(HEADER_SENTINEL), "{line}");
        let detail = line.strip_prefix(&format!("{DENIAL}: ")).unwrap();
        let is_detail = detail
            .strip_suffix(" (not-pinned)")
            .is_some_and(|id| id.len() == 68 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let is_summary = detail.ends_with(" more refused in the last second");
        assert!(is_detail || is_summary, "unexpected console line: {line}");
    }

    // A malformed list: its text never reaches the console.
    const LIST_SENTINEL: &str = "LIST-SENTINEL-4be7";
    next_window().await;
    replace_atomically(
        root.ws(),
        &format!(r#"{{"agents":{{}},"{LIST_SENTINEL}":true}}"#),
        0o644,
    );
    assert_eq!(
        probe(&relay.url, signing_key(first).to_bytes(), None).await,
        denied()
    );
    assert!(relay.wait_refusal(&peer_id_of_seed(first), "invalid"));
    assert!(
        relay
            .after_ready()
            .iter()
            .all(|line| !line.contains(LIST_SENTINEL)),
        "{:#?}",
        relay.after_ready()
    );
    // Upstream diagnostics (RUST_LOG=trace in this child) stay off the console.
    assert!(
        relay
            .after_ready()
            .iter()
            .all(|line| line.starts_with(DENIAL)),
        "{:#?}",
        relay.after_ready()
    );
    relay.stop();
}

// ── AC1 ─────────────────────────────────────────────────────────────────────

fn tokens_of_exec_start(unit: &str) -> Vec<String> {
    let line = unit
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .expect("an ExecStart line");
    line.trim_start_matches("ExecStart=")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Run a relay command line (exe first) and return how it ended.
fn run_relay_argv(argv: &[String], cwd: &Path, logs: &Path) -> Output {
    let child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .env("RUSTAIN_DATA_DIR", logs)
        .env("RUSTAIN_CONFIG_DIR", logs)
        .env("RUSTAIN_LOG_PATH", logs.join("relay.log"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    finish(child, Duration::from_secs(30))
}

/// AC1: no accidental open mode. Mutants M1a (neither option opens) and M1b
/// (`--open` wins when both are given).
#[test]
fn legacy_dev_and_service_invocations_cannot_open_the_relay() {
    let certs = certs();
    // A project that HAS transport pins: pins elsewhere never open or admit.
    let project = Cli::provisioned();
    std::fs::write(project.roster(), valid_roster(55)).expect("pins");
    let logs = logs_dir();
    // Occupy the ports: a relay that tried to bind would die on AddrInUse
    // instead of printing the refusal, so the refusal is demonstrably first.
    let squatter_http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let squatter_https = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http = squatter_http.local_addr().unwrap().to_string();
    let https = squatter_https.local_addr().unwrap().to_string();
    let exe = bin().to_owned();
    let cert = certs.cert.to_str().unwrap().to_owned();
    let key = certs.key.to_str().unwrap().to_owned();
    let tls = |extra: &[&str]| -> Vec<String> {
        let mut argv = vec![
            exe.clone(),
            "relay".into(),
            "serve".into(),
            "--http-addr".into(),
            http.clone(),
            "--https-addr".into(),
            https.clone(),
            "--quic-addr".into(),
            "127.0.0.1:0".into(),
            "--hostname".into(),
            "127.0.0.1".into(),
            "--cert".into(),
            cert.clone(),
            "--key".into(),
            key.clone(),
        ];
        argv.extend(extra.iter().map(|arg| (*arg).to_owned()));
        argv
    };

    // 1 — the invocations an operator already has: foreground TLS, `--dev`, and
    // the command line an older generated unit carried.
    let old_unit_command = {
        let plan_http = "0.0.0.0:80";
        let rendered = Command::new(bin())
            .args([
                "relay",
                "serve",
                "--print-service-unit",
                "--http-addr",
                plan_http,
                "--https-addr",
                "0.0.0.0:443",
                "--hostname",
                "relay.example",
                "--cert",
                "/etc/rustain/relay.crt",
                "--key",
                "/etc/rustain/relay.key",
                "--open",
            ])
            .output()
            .expect("render");
        assert!(rendered.status.success());
        let unit = String::from_utf8_lossy(&rendered.stdout).into_owned();
        // The pre-26.1 unit is the same line without the trailing choice.
        let mut tokens = tokens_of_exec_start(&unit);
        assert_eq!(tokens.pop().as_deref(), Some("--open"));
        tokens
    };
    assert!(
        !old_unit_command
            .iter()
            .any(|t| t == "--open" || t == "--admission-workspace"),
        "{old_unit_command:?}"
    );
    let bare = tempfile::tempdir().expect("bare directory");
    let dev = || vec![exe.clone(), "relay".into(), "serve".into(), "--dev".into()];
    for (what, argv, cwd) in [
        (
            "foreground TLS in a project with pins",
            tls(&[]),
            project.ws(),
        ),
        ("--dev in a bare directory", dev(), bare.path()),
        ("--dev in a project with pins", dev(), project.ws()),
    ] {
        let out = run_relay_argv(&argv, cwd, logs.path());
        assert!(
            !out.status.success(),
            "{what}: {}{}",
            out.stdout,
            out.stderr
        );
        assert!(
            !out.stdout.contains("relay listening"),
            "{what}: {}",
            out.stdout
        );
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(
            said.contains("--admission-workspace") && said.contains("--open"),
            "{what} must name both options: {said}"
        );
        assert!(
            !said.contains("in use"),
            "{what}: the refusal comes before any bind: {said}"
        );
    }
    // The rendered command of an old unit (executable swapped for this build and
    // the credential directory resolved the way systemd would).
    let mut old = old_unit_command;
    old[0] = exe.clone();
    let old: Vec<String> = old
        .into_iter()
        .map(|token| match token.as_str() {
            "%d/relay.crt" => cert.clone(),
            "%d/relay.key" => key.clone(),
            "0.0.0.0:80" => http.clone(),
            "0.0.0.0:443" => https.clone(),
            "0.0.0.0:7842" => "127.0.0.1:0".to_owned(),
            _ => token,
        })
        .collect();
    let out = run_relay_argv(&old, project.ws(), logs.path());
    assert!(!out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("relay listening"), "{}", out.stdout);

    // 2 — a unit cannot be rendered without the choice; with it, the unit keeps
    // exactly that choice.
    let render = |extra: &[&str]| {
        Command::new(bin())
            .args([
                "relay",
                "serve",
                "--print-service-unit",
                "--http-addr",
                "0.0.0.0:80",
                "--https-addr",
                "0.0.0.0:443",
                "--hostname",
                "relay.example",
                "--cert",
                "/etc/rustain/relay.crt",
                "--key",
                "/etc/rustain/relay.key",
            ])
            .args(extra)
            .output()
            .expect("render")
    };
    let none = render(&[]);
    assert!(!none.status.success(), "no unit without an explicit choice");
    assert!(String::from_utf8_lossy(&none.stdout).is_empty());
    let root = "/srv/rustain/relay-admission";
    let kept = render(&["--admission-workspace", root]);
    assert!(kept.status.success());
    let unit = String::from_utf8_lossy(&kept.stdout).into_owned();
    let exec = tokens_of_exec_start(&unit);
    assert_eq!(exec[exec.len() - 2..], ["--admission-workspace", root]);
    assert!(!exec.iter().any(|token| token == "--open"));
    let both = render(&["--admission-workspace", root, "--open"]);
    assert!(
        !both.status.success() && both.stdout.is_empty(),
        "both options in a unit"
    );

    // 3 — both options together are refused before binding, naming the conflict.
    let admission_root = Cli::provisioned();
    let both = run_relay_argv(
        &tls(&[
            "--open",
            "--admission-workspace",
            admission_root.ws().to_str().unwrap(),
        ]),
        project.ws(),
        logs.path(),
    );
    assert!(!both.status.success(), "{}{}", both.stdout, both.stderr);
    assert!(!both.stdout.contains("relay listening"), "{}", both.stdout);
    assert!(
        format!("{}{}", both.stdout, both.stderr).contains("contradict"),
        "{}{}",
        both.stdout,
        both.stderr
    );

    // 4 — the rendered admission command, run as systemd would, is admitting.
    let mut admission_argv = exec.clone();
    admission_argv[0] = exe.clone();
    let admission_root = Cli::provisioned();
    let rendered_run: Vec<String> = admission_argv
        .into_iter()
        .map(|token| match token.as_str() {
            "%d/relay.crt" => cert.clone(),
            "%d/relay.key" => key.clone(),
            "0.0.0.0:80" => "127.0.0.1:0".to_owned(),
            "0.0.0.0:443" => "127.0.0.1:0".to_owned(),
            "0.0.0.0:7842" => "127.0.0.1:0".to_owned(),
            t if t == root => admission_root.ws().to_str().unwrap().to_owned(),
            _ => token,
        })
        .collect();
    let mut child = Command::new(&rendered_run[0])
        .args(&rendered_run[1..])
        .current_dir(project.ws())
        .env("RUSTAIN_DATA_DIR", logs.path())
        .env("RUSTAIN_CONFIG_DIR", logs.path())
        .env("RUSTAIN_LOG_PATH", logs.path().join("relay.log"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn rendered command");
    let console = Arc::new(Console::default());
    pump(child.stdout.take().unwrap(), console.clone());
    pump(child.stderr.take().unwrap(), console.clone());
    let admitting = console
        .wait_for(DEADLINE, |lines| {
            lines
                .iter()
                .any(|l| l.contains("pinned endpoints only"))
                .then_some(())
        })
        .is_some();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        admitting,
        "the rendered admission command must start admitting: {:#?}",
        console.snapshot()
    );
}

/// AC1: `--open` serves any endpoint and says so; only the literal flag opens.
/// The mutant that makes a stranger carried without `--open` is M1a; the one
/// that lets `--open` beat an admission workspace is M1b.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_mode_needs_the_literal_flag_and_discloses_itself() {
    let certs = certs();
    let stranger = signing_key(120).to_bytes();

    // With `--open`: a stranger is carried, the ready output warns, and no
    // refusal line is ever printed.
    let mut open = RelayChild::spawn(&certs, &RelaySpec::new(Choice::Open));
    let ready = open.console.snapshot().join("\n");
    assert!(ready.contains("this relay is open"), "{ready}");
    assert!(
        ready.contains("anyone who knows its URL can use this relay's bandwidth"),
        "{ready}"
    );
    assert!(
        ready.contains("carries traffic for anyone holding its URL"),
        "{ready}"
    );
    assert_eq!(probe(&open.url, stranger, None).await, Probe::Connected);
    assert_eq!(
        probe(&open.url, signing_key(121).to_bytes(), None).await,
        Probe::Connected
    );
    assert!(
        open.after_ready().is_empty(),
        "open mode never prints a refusal: {:#?}",
        open.after_ready()
    );
    open.stop();

    // The rendered unit carries the same warning and the literal flag.
    let unit = Command::new(bin())
        .args([
            "relay",
            "serve",
            "--print-service-unit",
            "--http-addr",
            "0.0.0.0:80",
            "--https-addr",
            "0.0.0.0:443",
            "--hostname",
            "relay.example",
            "--cert",
            "/etc/rustain/relay.crt",
            "--key",
            "/etc/rustain/relay.key",
            "--open",
        ])
        .output()
        .expect("render");
    assert!(unit.status.success());
    let unit = String::from_utf8_lossy(&unit.stdout).into_owned();
    assert!(
        unit.lines().any(|line| line.starts_with("# WARNING")
            && line.contains("anyone who knows its URL can use this relay's bandwidth")),
        "{unit}"
    );
    assert_eq!(
        tokens_of_exec_start(&unit).last().map(String::as_str),
        Some("--open")
    );

    // Without the literal flag nothing opens it: not an environment variable, not
    // a `.rustain` config file, not a profile-shaped setting, not a lookalike flag.
    let project = Cli::provisioned();
    std::fs::write(
        project.ws().join(".rustain").join("relay.json"),
        r#"{"mode":"configured","open":true,"relays":[]}"#,
    )
    .expect("config");
    let logs = logs_dir();
    for argv_tail in [vec![], vec!["--opn"], vec!["--open=false"]] {
        let mut argv = relay_args(&certs, &RelaySpec::new(Choice::Neither));
        argv.insert(0, bin().to_owned());
        argv.extend(argv_tail.iter().map(|arg| (*arg).to_owned()));
        let child = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(project.ws())
            .env("RUSTAIN_DATA_DIR", logs.path())
            .env("RUSTAIN_CONFIG_DIR", logs.path())
            .env("RUSTAIN_LOG_PATH", logs.path().join("relay.log"))
            .env("RUSTAIN_RELAY_OPEN", "1")
            .env("RUSTAIN_OPEN", "1")
            .env("OPEN", "1")
            .env("RELAY_OPEN", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let out = finish(child, Duration::from_secs(30));
        assert!(
            !out.status.success(),
            "{argv_tail:?}: {}{}",
            out.stdout,
            out.stderr
        );
        assert!(
            !out.stdout.contains("relay listening"),
            "{argv_tail:?}: {}",
            out.stdout
        );
    }

    // Control: the SAME stranger under an admission workspace is refused.
    let root = Cli::provisioned();
    let mut closed = RelayChild::spawn(&certs, &RelaySpec::new(Choice::Admission(root.ws())));
    assert!(
        !closed
            .console
            .snapshot()
            .join("\n")
            .contains("this relay is open"),
        "an admitting relay must not claim to be open"
    );
    assert_eq!(probe(&closed.url, stranger, None).await, denied());
    closed.stop();

    // Both options: refused before any socket, even though `--open` is present.
    let (code, lines) = RelayChild::try_spawn(&certs, &RelaySpec::new(Choice::Both(root.ws())))
        .err()
        .expect("--open with --admission-workspace must refuse");
    assert_ne!(code, Some(0), "{lines:#?}");
    assert!(!lines.join("\n").contains("relay listening"), "{lines:#?}");
}

// ── AC7 ─────────────────────────────────────────────────────────────────────

/// AC7, relay build: a relay is started by one explicit verb and nothing else.
/// (The default-build half, "a build without the feature cannot serve", is
/// `relay_serving_remains_opt_in` in `conformance_26_1_relay_optin.rs`, which
/// runs in the default suite.)
#[test]
fn relay_serving_remains_opt_in_in_a_relay_build() {
    let host = Cli::provisioned();
    std::fs::write(host.roster(), valid_roster(7)).expect("pins");
    mode(&host.roster(), 0o644);
    host.use_relay("https://127.0.0.1:9/");
    for args in [
        vec!["--version"],
        vec!["peer", "list"],
        vec!["relay", "--help"],
        vec!["relay", "serve", "--help"],
    ] {
        let out = host.run(&args);
        assert!(
            !out.stdout.contains("relay listening"),
            "{args:?} must not start a relay: {}",
            out.stdout
        );
    }
    // Having transport pins and a relay config in the working directory is not a
    // request to serve.
    let out = host.run(&["relay", "serve", "--dev"]);
    assert!(!out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("relay listening"), "{}", out.stdout);
}

/// The sockets a process holds, as their remote ends, read from /proc.
#[cfg(target_os = "linux")]
fn remote_ends(pid: u32) -> std::collections::BTreeSet<std::net::SocketAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    let mut inodes = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
        for entry in entries.flatten() {
            if let Ok(target) = std::fs::read_link(entry.path())
                && let Some(inode) = target
                    .to_string_lossy()
                    .strip_prefix("socket:[")
                    .and_then(|rest| rest.strip_suffix(']').map(str::to_owned))
            {
                inodes.insert(inode);
            }
        }
    }
    let mut remotes = std::collections::BTreeSet::new();
    for table in ["tcp", "tcp6", "udp", "udp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/net/{table}")) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let columns: Vec<&str> = line.split_whitespace().collect();
            if columns.len() < 10 || !inodes.contains(columns[9]) {
                continue;
            }
            let Some((ip_hex, port_hex)) = columns[2].rsplit_once(':') else {
                continue;
            };
            let port = u16::from_str_radix(port_hex, 16).unwrap_or(0);
            let ip = match ip_hex.len() {
                8 => {
                    let raw = u32::from_str_radix(ip_hex, 16).unwrap_or(0);
                    IpAddr::V4(Ipv4Addr::from(raw.swap_bytes()))
                }
                32 => {
                    let mut bytes = [0u8; 16];
                    for (index, word) in ip_hex.as_bytes().chunks(8).enumerate() {
                        let raw = u32::from_str_radix(std::str::from_utf8(word).unwrap(), 16)
                            .unwrap_or(0);
                        bytes[index * 4..index * 4 + 4]
                            .copy_from_slice(&raw.swap_bytes().to_be_bytes());
                    }
                    let v6 = Ipv6Addr::from(bytes);
                    IpAddr::V6(v6)
                }
                _ => continue,
            };
            if ip.is_unspecified() && port == 0 {
                continue;
            }
            remotes.insert(SocketAddr::new(ip, port));
        }
    }
    remotes
}

/// AC7: the configured-relay ping contacts no vendor relay or discovery service,
/// and a peer ticket alone never widens the dial set.
///
/// ⚠ No network namespace exists in this container, so public egress cannot be
/// blocked (RR-261-6). The destinations are *observed* instead: every socket of
/// the pinging process is sampled from /proc for the whole run, and the process's
/// own debug log is scanned for any address or URL outside the one relay.
/// Positive controls: the sampler must see the relay connection, and the log
/// must name the relay, or the absence below would be vacuous.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_only_ping_has_no_vendor_egress() {
    let mut scene = Scene::new().await;
    // The server's ticket, widened with a relay nobody configured.
    const STRAY: &str = "https://203.0.113.50:443/";
    let mut bundle: serde_json::Value =
        serde_json::from_slice(scene.server.relay_only.as_bytes()).expect("bundle");
    bundle["addrs"]
        .as_array_mut()
        .expect("addrs")
        .push(serde_json::json!({ "Relay": STRAY }));
    let widened = ticket_for(SERVER_SEED, vec![bundle.to_string().into_bytes()]);
    let added = scene
        .hq
        .peer_add("server", &widened, &["--allow-local-addresses"]);
    assert!(added.status.success(), "{}{}", added.stdout, added.stderr);

    let mut command = scene.hq.command(&["peer", "ping", "server"]);
    command.env("RUST_LOG", "debug").stdin(Stdio::null());
    let child = command.spawn().expect("spawn ping");
    let pid = child.id();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut seen = std::collections::BTreeSet::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                seen.extend(remote_ends(pid));
                std::thread::sleep(Duration::from_millis(2));
            }
            seen
        })
    };
    let out = finish(child, DEADLINE);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let seen = sampler.join().expect("sampler");
    assert_relayed_answer(&out, &scene.relay.url);

    // Positive control: the sampler really saw this process talk to the relay.
    let relay_port = scene.relay.https_port;
    assert!(
        seen.iter()
            .any(|remote| remote.ip().is_loopback() && remote.port() == relay_port),
        "the sampler must observe the relay connection, or it observed nothing: {seen:?}"
    );
    // Every destination the process held a socket to is this host.
    let foreign: Vec<_> = seen
        .iter()
        .filter(|remote| !remote.ip().is_loopback())
        .collect();
    assert!(
        foreign.is_empty(),
        "contacted a non-local destination: {foreign:?}"
    );

    // The debug log names exactly one remote origin: the configured relay.
    let mut log = String::new();
    for entry in std::fs::read_dir(scene.hq.data.path())
        .expect("data dir")
        .flatten()
    {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("rustain.log")
        {
            log.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
        }
    }
    assert!(
        log.contains(&scene.relay.url),
        "positive control: the log names the relay"
    );
    for vendor in [
        "iroh.link",
        "iroh.network",
        "n0.computer",
        "dns.iroh",
        "pkarr",
        "203.0.113",
    ] {
        assert!(!log.contains(vendor), "the debug log mentions {vendor}");
    }
    scene.relay.stop();
    scene.server.stop().await;
}
