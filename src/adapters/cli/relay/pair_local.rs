//! `relay pair-local` — run-owned local pairing (Story 26.2, ADR-26-2-01
//! Amendment 1).
//!
//! **LOCAL ONLY — single OS user.** A second, explicitly named deployment for one
//! machine and one account, started with no privilege and installing nothing. It
//! is not a lighter configuration of the installed units: in the installed
//! deployment three accounts are an OS boundary; here every child trusts the
//! invoking user, and the same user is not isolated from a malicious process of
//! that user. A local run is never the installed, two-machine or forced-relay
//! witness.
//!
//! # What one run is
//!
//! A new directory (it must not exist; created `0700` under a checked ancestor)
//! holding an empty `0600` roster, a private publisher state directory and two
//! Unix sockets, plus — in memory only — a fresh certificate authority and the
//! keys of two loopback TLS listeners signed by it:
//!
//! * the **registrar** and the **publisher**, the same services the installed
//!   deployment runs, the publisher independently verifying both votes through
//!   the same roster transaction (policy: owned by this user, `0600`);
//! * the **relay**, admitting only the roster's keys, which starts empty and which
//!   nothing writes except that publisher.
//!
//! The scope authorizes *mint* for the one named issuer, never votes and never
//! data pins. Starting again never reuses a CA, a grant, a pin or a secret, and
//! stopping closes the sockets and removes only what this run created.
//!
//! # How a participating process joins
//!
//! `--pair-local-run <dir> --pair-local-ca-fd <fd>`, both, on the participating
//! process: the descriptor is a read-only handle on the run's public CA
//! certificate. [`activate`] connects to the run's control socket (owner-only,
//! peer credentials checked both ways), and the live supervisor confirms the CA's
//! digest before any client is built; a stale or foreign run, a changed CA, or a
//! flag outside a live run is refused before any network I/O. The trust it gives
//! is handed explicitly to the two clients of the run's origins (see
//! [`crate::adapters::pair_tls::TlsScope`]); nothing global changes.

use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::adapters::cli::relay::pair_publish::{
    self, Publisher, PublisherConfig, RosterPolicy, SocketHandle, bind_socket, peer_uid, read_line,
    serve_socket,
};
use crate::adapters::cli::relay::pair_register::{Registrar, RegistrarConfig, SocketLink};
use crate::adapters::pair_rendezvous::{ServerHandle, serve};
use crate::adapters::pair_tls::{RunAuthority, ServerIdentity, TlsScope, ca_digest};
use crate::adapters::peer_authority::{BoottimeClock, RegistrarStore};
use crate::adapters::relay_admission::{RefusalReporter, safe};
use crate::adapters::relay_server::ScopedRelay;
use crate::domain::services::pairing::{Hex, PublicKey};

/// Why a local run, or a participant's join, was refused. Every message says what
/// was not started and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRefusal {
    /// Run as root: a local run needs no privilege and refuses to have it.
    Privileged,
    /// The run directory is not an absolute path.
    NotAbsolute,
    /// The run directory already exists: a run never adopts earlier material.
    Exists,
    /// The directory above the run is not a checked, trusted ancestor.
    UnsafeAncestor,
    /// Another filesystem or I/O problem, with its cause.
    Io(String),
    /// Only one of the two local flags was given.
    IncompleteFlags,
    /// No live supervisor answers at the run's control socket.
    NotLive,
    /// The CA descriptor is not a small read-only regular file holding one
    /// certificate.
    BadCa,
    /// The live supervisor does not recognise this CA, or its origins are not
    /// loopback literals.
    Foreign,
    /// A relay or origin other than the run's was asked for.
    OutsideRun(String),
    /// The relay did not stop as asked; it is not serving.
    RelayCut(String),
    /// The relay could not come back on the ports it had.
    RelayNotRestored,
}

impl LocalRefusal {
    /// The operator-facing reason.
    #[must_use]
    pub fn statement(&self) -> String {
        match self {
            Self::Privileged => "relay pair-local runs as an ordinary user and refuses to run as \
                root. Nothing was started."
                .to_owned(),
            Self::NotAbsolute => {
                "--run-dir must be an absolute path. Nothing was started.".to_owned()
            }
            Self::Exists => "the run directory already exists. A run never adopts earlier \
                material: choose a new directory. Nothing was started."
                .to_owned(),
            Self::UnsafeAncestor => "the directory above the run is not one this account can \
                trust (a symlink, another user's directory, or writable by others). Nothing was \
                started."
                .to_owned(),
            Self::Io(cause) => {
                format!("the run could not be prepared: {cause}. Nothing was started.")
            }
            Self::IncompleteFlags => "--pair-local-run and --pair-local-ca-fd go together; pass \
                both or neither."
                .to_owned(),
            Self::NotLive => "no live local pairing run answers at that directory. The local \
                trust flags work only against a running `rustain relay pair-local`."
                .to_owned(),
            Self::BadCa => "--pair-local-ca-fd must be a read-only descriptor of the run's \
                public CA certificate."
                .to_owned(),
            Self::Foreign => "the running pairing supervisor does not recognise that CA. \
                This descriptor belongs to another run."
                .to_owned(),
            Self::OutsideRun(what) => format!(
                "{what} is not part of this local run. A local run talks only to its own \
                 loopback origins."
            ),
            Self::RelayCut(cause) => format!("the relay did not stop cleanly ({cause})."),
            Self::RelayNotRestored => "the relay could not come back on the ports it had \
                (something else holds one, or it could not start), so it stays stopped: a run \
                never moves its relay to other ports."
                .to_owned(),
        }
    }
}

impl std::fmt::Display for LocalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.statement())
    }
}

impl std::error::Error for LocalRefusal {}

fn euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

// ─── the control socket ─────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyRequest {
    op: String,
    ca_sha256: Hex<32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyReply {
    ok: bool,
    run: Option<Hex<16>>,
    registrar: Option<String>,
    relay: Option<String>,
}

/// The origins a verified participant is allowed to talk to.
#[derive(Clone, Debug)]
pub struct LocalScope {
    /// The run directory.
    pub run_dir: PathBuf,
    /// This run's identifier.
    pub run: Hex<16>,
    /// The registrar origin: `https://127.0.0.1:<port>`.
    pub registrar_origin: String,
    /// The relay URL: `https://127.0.0.1:<port>/`.
    pub relay_url: String,
    /// Exactly this run's CA.
    pub tls: TlsScope,
}

fn is_loopback_origin(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|url| {
        url.scheme() == "https"
            && matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
            && url.port().is_some_and(|port| port != 0)
            && url.username().is_empty()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

impl LocalScope {
    /// What an endpoint of this run is confined to.
    #[must_use]
    pub fn run_scope(&self) -> crate::adapters::iroh::RunScope {
        crate::adapters::iroh::RunScope {
            relay_url: self.relay_url.clone(),
            ca: self.tls.iroh_ca_config(),
        }
    }

    /// Whether `origin` is this run's registrar origin.
    pub fn permit_registrar(&self, origin: &str) -> Result<(), LocalRefusal> {
        if origin == self.registrar_origin {
            Ok(())
        } else {
            Err(LocalRefusal::OutsideRun(format!("the origin {origin}")))
        }
    }

    /// Whether every relay in `urls` is this run's relay, and there is at least
    /// one. A configuration that names another relay, or none, is refused.
    pub fn permit_relays(&self, urls: &[String]) -> Result<(), LocalRefusal> {
        if urls.is_empty() {
            return Err(LocalRefusal::OutsideRun(
                "a configuration with no relay".to_owned(),
            ));
        }
        match urls.iter().find(|url| **url != self.relay_url) {
            Some(other) => Err(LocalRefusal::OutsideRun(format!("the relay {other}"))),
            None => Ok(()),
        }
    }
}

static PROCESS_SCOPE: OnceLock<LocalScope> = OnceLock::new();

/// The scope this process joined, if it was started with the local flags.
#[must_use]
pub fn process_scope() -> Option<&'static LocalScope> {
    PROCESS_SCOPE.get()
}

/// Join a live local run for this process. Both flags are required; nothing is
/// dialled before the live supervisor has confirmed the CA.
pub fn activate_process(
    run_dir: Option<&Path>,
    ca_fd: Option<i32>,
) -> Result<Option<&'static LocalScope>, LocalRefusal> {
    let (run_dir, ca_fd) = match (run_dir, ca_fd) {
        (None, None) => return Ok(None),
        (Some(run), Some(fd)) => (run, fd),
        _ => return Err(LocalRefusal::IncompleteFlags),
    };
    let scope = activate(run_dir, ca_fd)?;
    Ok(Some(PROCESS_SCOPE.get_or_init(|| scope)))
}

/// Read the public CA from `fd` (and close it): a small, read-only, regular file
/// with exactly one certificate.
fn read_ca(fd: i32) -> Result<Vec<u8>, LocalRefusal> {
    // SAFETY: `fcntl` with `F_GETFL` only inspects the descriptor; a bad number
    // reports `-1`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Err(LocalRefusal::BadCa);
    }
    // SAFETY: the flag check above proved `fd` is an open descriptor; ownership
    // passes to this `File`, which closes it on drop so it is never inherited by
    // a model or tool subprocess.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|_| LocalRefusal::BadCa)?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > 16 * 1024 {
        return Err(LocalRefusal::BadCa);
    }
    let mut text = Vec::new();
    std::io::Read::read_to_end(&mut &file, &mut text).map_err(|_| LocalRefusal::BadCa)?;
    let mut remaining = text.as_slice();
    let mut certs = rustls_pemfile::certs(&mut remaining);
    let first = certs
        .next()
        .and_then(Result::ok)
        .ok_or(LocalRefusal::BadCa)?;
    if certs.next().is_some() {
        return Err(LocalRefusal::BadCa);
    }
    Ok(first.as_ref().to_vec())
}

/// Join the run at `run_dir` with the CA on `ca_fd`.
pub fn activate(run_dir: &Path, ca_fd: i32) -> Result<LocalScope, LocalRefusal> {
    if !run_dir.is_absolute() {
        return Err(LocalRefusal::NotAbsolute);
    }
    let ca_der = read_ca(ca_fd)?;
    let socket = run_dir.join("control.sock");
    let meta = std::fs::symlink_metadata(&socket).map_err(|_| LocalRefusal::NotLive)?;
    if !meta.file_type().is_socket() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return Err(LocalRefusal::NotLive);
    }
    let stream = UnixStream::connect(&socket).map_err(|_| LocalRefusal::NotLive)?;
    // The other end must be this user's process: a socket planted by someone else
    // cannot be talked into vouching for a CA.
    if peer_uid(&stream).ok() != Some(euid()) {
        return Err(LocalRefusal::NotLive);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| LocalRefusal::Io(error.to_string()))?;
    let mut request = serde_json::to_vec(&VerifyRequest {
        op: "verify".to_owned(),
        ca_sha256: Hex(ca_digest(&ca_der)),
    })
    .map_err(|error| LocalRefusal::Io(error.to_string()))?;
    request.push(b'\n');
    std::io::Write::write_all(&mut &stream, &request).map_err(|_| LocalRefusal::NotLive)?;
    let line = read_line(&stream, deadline).map_err(|_| LocalRefusal::NotLive)?;
    let reply: VerifyReply = serde_json::from_slice(&line).map_err(|_| LocalRefusal::Foreign)?;
    let (true, Some(run), Some(registrar), Some(relay)) =
        (reply.ok, reply.run, reply.registrar, reply.relay)
    else {
        return Err(LocalRefusal::Foreign);
    };
    if !is_loopback_origin(&registrar) || !is_loopback_origin(&relay) {
        return Err(LocalRefusal::Foreign);
    }
    Ok(LocalScope {
        run_dir: run_dir.to_path_buf(),
        run,
        registrar_origin: registrar,
        relay_url: relay,
        tls: TlsScope::Local { ca_der },
    })
}

// ─── the supervisor ─────────────────────────────────────────────────────────

/// What `relay pair-local` was asked for.
#[derive(Clone, Debug)]
pub struct LocalArgs {
    /// The new directory this run owns.
    pub run_dir: PathBuf,
    /// The one server identity the run lets mint.
    pub issuer: PublicKey,
}

/// A started run. Dropping it stops everything and removes what it created.
pub struct LocalRun {
    /// The run identifier.
    pub run: Hex<16>,
    /// The registrar origin.
    pub registrar_origin: String,
    /// The relay URL.
    pub relay_url: String,
    /// Where the public CA certificate is, for an operator to open on a descriptor.
    pub ca_path: PathBuf,
    /// The relay's own admission root (its roster is the run's only grant).
    pub roster_root: PathBuf,
    run_dir: PathBuf,
    identity: (u64, u64),
    relay: Option<iroh_relay::server::Server>,
    /// The relay's leaf certificate and the three addresses it bound, kept so a restore
    /// brings back the same relay: same name, same ports, same admission root.
    relay_leaf: ServerIdentity,
    relay_plan: ScopedRelay,
    /// A stop in progress, in a task of its own.
    stopping: Option<tokio::task::JoinHandle<Result<(), String>>>,
    _registrar: ServerHandle,
    _publisher: SocketHandle,
    control: Option<ControlHandle>,
}

struct ControlHandle {
    path: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ControlHandle {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl LocalRun {
    /// The relay, to be awaited by the caller. `None` while it is cut.
    pub fn relay_mut(&mut self) -> Option<&mut iroh_relay::server::Server> {
        self.relay.as_mut()
    }

    /// Whether the relay is serving. A relay whose supervisor ended on its own is not:
    /// it is forgotten here, so a restore then really restores.
    pub async fn relay_running(&mut self) -> bool {
        let Some(relay) = self.relay.as_mut() else {
            return false;
        };
        if tokio::time::timeout(Duration::ZERO, relay.join())
            .await
            .is_ok()
        {
            self.relay = None;
            return false;
        }
        true
    }

    /// Stop the relay: its three listeners close and every session through it ends.
    /// Nothing else changes: the registrar, the publisher, the control socket, the
    /// admission file and the leaf certificate stay as they are. Cutting a relay that is
    /// already cut does nothing.
    ///
    /// The stop runs in a task of its own, kept by the run: a caller that drops this
    /// future (a `select!`, a step timeout) cannot leave the stop half done with the
    /// clients still connected, and the next cut or restore waits for it to end.
    pub async fn cut_relay(&mut self) -> Result<(), LocalRefusal> {
        if let Some(relay) = self.relay.take() {
            // The server disconnects the clients of the moment and only then ends the
            // handshakes still under way: a client that registers in between would keep
            // its session. A second sweep, when no handshake is left, ends it.
            let service = relay.relay_service().cloned();
            self.stopping = Some(tokio::spawn(async move {
                let stopped = relay.shutdown().await;
                if let Some(service) = service {
                    service.shutdown().await;
                }
                stopped.map_err(|error| error.to_string())
            }));
        }
        self.finish_stop().await
    }

    /// Wait for a stop in progress, for at most [`RELAY_STOP_BOUND`]. A stop that takes
    /// longer is reported and left running, never aborted.
    async fn finish_stop(&mut self) -> Result<(), LocalRefusal> {
        // The handle stays in the run while it is awaited: a caller that drops this
        // future leaves it there for the next call.
        let Some(handle) = self.stopping.as_mut() else {
            return Ok(());
        };
        match tokio::time::timeout(RELAY_STOP_BOUND, handle).await {
            Ok(outcome) => {
                self.stopping = None;
                match outcome {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(cause)) => Err(LocalRefusal::RelayCut(cause)),
                    Err(_) => Err(LocalRefusal::RelayCut(
                        "its stop task ended abnormally".to_owned(),
                    )),
                }
            }
            Err(_) => Err(LocalRefusal::RelayCut(
                "it is still stopping after ten seconds, and the stop is not aborted".to_owned(),
            )),
        }
    }

    /// Bring the relay back: the same leaf certificate, the same admission root and
    /// reporter, the same three addresses. If any of those addresses can no longer be
    /// bound the relay stays cut and this says so; it never starts on other ports, and
    /// restoring a relay that is serving does nothing. Before each attempt all three
    /// addresses are probed with plain sockets, so a relay never starts on the ports it
    /// could still bind and then fail on the one it could not.
    pub async fn restore_relay(&mut self) -> Result<(), LocalRefusal> {
        if self.relay_running().await {
            return Ok(());
        }
        self.finish_stop().await?;
        // The listeners of the relay that was just cut may still be closing: an attempt
        // that fails is tried again for a short, fixed time, on the same addresses,
        // before it is called lost.
        let deadline = Instant::now() + RELAY_REBIND_BOUND;
        let relay = loop {
            if addresses_free(&self.relay_plan) {
                let config = self
                    .relay_leaf
                    .relay_server_config()
                    .map_err(|_| LocalRefusal::RelayNotRestored)?;
                if let Ok(relay) = crate::adapters::relay_server::spawn_scoped_relay_at(
                    &self.roster_root,
                    config,
                    &self.relay_plan,
                )
                .await
                {
                    break relay;
                }
            }
            if Instant::now() >= deadline {
                return Err(LocalRefusal::RelayNotRestored);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        if !self.relay_plan.is_bound_by(&relay) {
            drop(relay);
            return Err(LocalRefusal::RelayNotRestored);
        }
        self.relay = Some(relay);
        Ok(())
    }
}

/// Whether all three addresses of the relay can be bound right now, probed with plain
/// sockets that are closed again at once.
fn addresses_free(plan: &ScopedRelay) -> bool {
    std::net::TcpListener::bind(plan.http).is_ok()
        && std::net::TcpListener::bind(plan.https).is_ok()
        && std::net::UdpSocket::bind(plan.quic).is_ok()
}

/// How long a cut waits for the relay's graceful stop. When it is exceeded the stop is
/// reported as still running; it is not aborted.
const RELAY_STOP_BOUND: Duration = Duration::from_secs(10);

/// How long a restore keeps trying its own addresses while the old listeners close.
const RELAY_REBIND_BOUND: Duration = Duration::from_secs(2);

impl Drop for LocalRun {
    fn drop(&mut self) {
        // Sockets first, then exactly the directory this run made, and only if it
        // is still that directory.
        drop(self.control.take());
        drop(self.relay.take());
        let same = std::fs::symlink_metadata(&self.run_dir)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity);
        if same {
            let _ = std::fs::remove_dir_all(&self.run_dir);
        }
    }
}

fn io(error: impl std::fmt::Display) -> LocalRefusal {
    LocalRefusal::Io(error.to_string())
}

fn make_dir(path: &Path) -> Result<(), LocalRefusal> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                LocalRefusal::Exists
            } else {
                io(error)
            }
        })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(io)
}

/// Create the run's private files: workspace with an empty `0600` roster, the
/// publisher's state directory.
fn prepare(args: &LocalArgs) -> Result<(PathBuf, PathBuf, (u64, u64)), LocalRefusal> {
    if euid() == 0 {
        return Err(LocalRefusal::Privileged);
    }
    if !args.run_dir.is_absolute() {
        return Err(LocalRefusal::NotAbsolute);
    }
    let name = args.run_dir.file_name().ok_or(LocalRefusal::NotAbsolute)?;
    let parent = args.run_dir.parent().ok_or(LocalRefusal::NotAbsolute)?;
    // The same descriptor walk the relay reader uses on its admission root.
    let _ancestor = safe::open_root(parent).map_err(|_| LocalRefusal::UnsafeAncestor)?;
    let run = parent.join(name);
    make_dir(&run)?;
    let meta = std::fs::symlink_metadata(&run).map_err(io)?;
    let identity = (meta.dev(), meta.ino());
    let workspace = run.join("workspace");
    let state = run.join("state");
    make_dir(&workspace)?;
    make_dir(&workspace.join(".rustain"))?;
    make_dir(&state)?;
    crate::adapters::peer_authority::create_private_roster(&workspace).map_err(io)?;
    Ok((workspace, state, identity))
}

fn start_control(
    path: &Path,
    run: Hex<16>,
    ca: [u8; 32],
    registrar: String,
    relay: String,
) -> Result<ControlHandle, LocalRefusal> {
    let listener: UnixListener = bind_socket(path, 0o600).map_err(LocalRefusal::Io)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let _ = listener.set_nonblocking(true);
    let thread = std::thread::spawn(move || {
        loop {
            if flag.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(_) => continue,
            };
            // Only this user's processes may ask; anyone else gets silence.
            if peer_uid(&stream).ok() != Some(euid()) {
                continue;
            }
            let Ok(line) = read_line(&stream, Instant::now() + Duration::from_secs(5)) else {
                continue;
            };
            let known = serde_json::from_slice::<VerifyRequest>(&line)
                .is_ok_and(|request| request.op == "verify" && request.ca_sha256.0 == ca);
            let reply = if known {
                VerifyReply {
                    ok: true,
                    run: Some(run),
                    registrar: Some(registrar.clone()),
                    relay: Some(relay.clone()),
                }
            } else {
                VerifyReply {
                    ok: false,
                    run: None,
                    registrar: None,
                    relay: None,
                }
            };
            if let Ok(mut text) = serde_json::to_vec(&reply) {
                text.push(b'\n');
                let _ = std::io::Write::write_all(&mut &stream, &text);
            }
        }
    });
    Ok(ControlHandle {
        path: path.to_path_buf(),
        stop,
        thread: Some(thread),
    })
}

/// What else a run may be asked for. The default is what `relay pair-local` runs with.
#[derive(Clone, Debug, Default)]
pub struct LocalOptions {
    /// Where the relay's admission refusals are reported; `None` is the operator's stderr.
    pub reporter: Option<Arc<RefusalReporter>>,
}

/// Start a run: files, publisher, registrar, relay, control socket.
pub async fn start(args: &LocalArgs) -> Result<LocalRun, LocalRefusal> {
    start_with(args, &LocalOptions::default()).await
}

/// [`start`] with `options`.
pub async fn start_with(
    args: &LocalArgs,
    options: &LocalOptions,
) -> Result<LocalRun, LocalRefusal> {
    let (workspace, state, identity) = prepare(args)?;
    let run_dir = args.run_dir.clone();
    // From here on a failure must take the half-made run with it.
    let guard = scopeguard::guard((run_dir.clone(), identity), |(dir, identity)| {
        if std::fs::symlink_metadata(&dir).is_ok_and(|meta| (meta.dev(), meta.ino()) == identity) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    });
    let uid = euid();
    let clock = Arc::new(BoottimeClock::new().map_err(LocalRefusal::Io)?);
    let publisher_state = state.join("publisher");
    make_dir(&publisher_state)?;
    // The registrar's address is fixed before the publisher exists: the publisher
    // is provisioned with the origin it serves, as the installed one is.
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    let tcp = std::net::TcpListener::bind((loopback, 0)).map_err(io)?;
    let registrar_origin = format!("https://127.0.0.1:{}", tcp.local_addr().map_err(io)?.port());
    let publisher = Arc::new(
        Publisher::open(
            PublisherConfig {
                root: workspace.clone(),
                issuer: args.issuer,
                state_dir: publisher_state,
                policy: RosterPolicy::Run { uid },
                origin: registrar_origin.clone(),
            },
            clock.clone(),
        )
        .map_err(LocalRefusal::Io)?,
    );
    let publisher_socket = run_dir.join("publish.sock");
    let listener = bind_socket(&publisher_socket, 0o600).map_err(LocalRefusal::Io)?;
    let publisher_handle = serve_socket(publisher, listener, publisher_socket.clone(), uid);

    let authority = RunAuthority::generate().map_err(LocalRefusal::Io)?;
    let registrar_identity = authority.issue(loopback.into()).map_err(LocalRefusal::Io)?;
    let relay_identity = authority.issue(loopback.into()).map_err(LocalRefusal::Io)?;

    let registrar = Registrar::open(
        RegistrarConfig {
            origin: registrar_origin.clone(),
            issuer: args.issuer,
        },
        clock,
        RegistrarStore::new(state.join("registrar.json")),
        Box::new(SocketLink(publisher_socket)),
    )
    .map_err(LocalRefusal::Io)?;
    let registrar_handle = serve(
        tcp,
        Some(
            registrar_identity
                .server_config()
                .map_err(LocalRefusal::Io)?,
        ),
        Arc::new(registrar),
    )
    .map_err(io)?;

    let reporter = options
        .reporter
        .clone()
        .unwrap_or_else(RefusalReporter::stderr);
    let relay = crate::adapters::relay_server::spawn_scoped_relay_at(
        &workspace,
        relay_identity
            .relay_server_config()
            .map_err(LocalRefusal::Io)?,
        &ScopedRelay {
            reporter: Arc::clone(&reporter),
            ..ScopedRelay::default()
        },
    )
    .await
    .map_err(io)?;
    let relay_plan = ScopedRelay::listening_on(&relay, reporter)
        .ok_or_else(|| LocalRefusal::Io("the relay has no TLS address".to_owned()))?;
    let relay_addr = relay_plan.https;
    let relay_url = format!("https://127.0.0.1:{}/", relay_addr.port());

    let ca_path = run_dir.join("ca.pem");
    std::fs::write(&ca_path, authority.pem()).map_err(io)?;
    std::fs::set_permissions(&ca_path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;

    let mut run_id = [0_u8; 16];
    rand_core::RngCore::try_fill_bytes(&mut rand_core::OsRng, &mut run_id).map_err(io)?;
    let run = Hex(run_id);
    let control = start_control(
        &run_dir.join("control.sock"),
        run,
        ca_digest(authority.der()),
        registrar_origin.clone(),
        relay_url.clone(),
    )?;
    let _ = scopeguard::ScopeGuard::into_inner(guard);
    Ok(LocalRun {
        run,
        registrar_origin,
        relay_url,
        ca_path,
        roster_root: workspace,
        run_dir,
        identity,
        relay: Some(relay),
        relay_leaf: relay_identity,
        relay_plan,
        stopping: None,
        _registrar: registrar_handle,
        _publisher: publisher_handle,
        control: Some(control),
    })
}

/// `rustain relay pair-local`: start, say what is running, stop on Ctrl-C.
pub async fn run(args: &LocalArgs) -> Result<i32, LocalRefusal> {
    let mut run = start(args).await?;
    println!("LOCAL ONLY — single OS user. This run trusts every process of your account.");
    println!("  run directory   {}", args.run_dir.display());
    println!("  registrar       {}", run.registrar_origin);
    println!("  relay           {}", run.relay_url);
    println!("  public CA       {}", run.ca_path.display());
    println!(
        "Participating processes: open the CA read-only on a descriptor and pass \
         --pair-local-run {} --pair-local-ca-fd <fd>.",
        args.run_dir.display()
    );
    println!(
        "The relay carries no key until both people confirm. Ctrl-C stops the run and removes it."
    );
    let stopped = {
        let Some(relay) = run.relay_mut() else {
            return Ok(1);
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => false,
            _ = relay.join() => true,
        }
    };
    drop(run);
    Ok(i32::from(stopped))
}

#[cfg(test)]
mod tests {
    use std::os::fd::IntoRawFd as _;

    use super::*;

    fn issuer() -> PublicKey {
        Hex([4; 32])
    }

    fn base() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("mode");
        dir
    }

    fn ca_fd(path: &Path) -> i32 {
        std::fs::File::open(path).expect("open").into_raw_fd()
    }

    #[tokio::test]
    async fn a_run_creates_private_files_an_empty_roster_and_cleans_up_only_itself() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let base = base();
            let dir = base.path().join("run");
            let run = start(&LocalArgs {
                run_dir: dir.clone(),
                issuer: issuer(),
            })
            .await
            .expect("starts");
            for path in [
                &dir,
                &dir.join("workspace"),
                &dir.join("workspace/.rustain"),
                &dir.join("state"),
            ] {
                assert_eq!(
                    std::fs::metadata(path).expect("meta").mode() & 0o777,
                    0o700,
                    "{path:?}"
                );
            }
            let roster = dir.join("workspace/.rustain/p2p.json");
            assert_eq!(
                std::fs::metadata(&roster).expect("meta").mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::read_to_string(&roster).expect("roster"),
                "{\"agents\":{}}\n"
            );
            assert!(run.registrar_origin.starts_with("https://127.0.0.1:"));
            assert!(
                run.relay_url.starts_with("https://127.0.0.1:") && run.relay_url.ends_with('/')
            );
            let sibling = base.path().join("sibling");
            std::fs::write(&sibling, "mine").expect("sibling");
            drop(run);
            assert!(!dir.exists(), "the run removes what it created");
            assert!(sibling.exists(), "and nothing else");
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn an_existing_directory_a_relative_path_and_an_unsafe_ancestor_are_refused_untouched() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let base = base();
            let existing = base.path().join("run");
            std::fs::create_dir(&existing).expect("dir");
            std::fs::write(existing.join("keep"), "x").expect("file");
            let refused = start(&LocalArgs {
                run_dir: existing.clone(),
                issuer: issuer(),
            })
            .await
            .err()
            .expect("refused");
            assert_eq!(refused, LocalRefusal::Exists);
            assert!(
                existing.join("keep").exists(),
                "an existing directory is never adopted or removed"
            );
            assert_eq!(
                start(&LocalArgs {
                    run_dir: PathBuf::from("relative/run"),
                    issuer: issuer(),
                })
                .await
                .err(),
                Some(LocalRefusal::NotAbsolute)
            );
            let open = base.path().join("open");
            std::fs::create_dir(&open).expect("dir");
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("mode");
            assert_eq!(
                start(&LocalArgs {
                    run_dir: open.join("run"),
                    issuer: issuer(),
                })
                .await
                .err(),
                Some(LocalRefusal::UnsafeAncestor)
            );
            let link = base.path().join("link");
            std::os::unix::fs::symlink(&open, &link).expect("symlink");
            assert!(
                start(&LocalArgs {
                    run_dir: link.join("run"),
                    issuer: issuer(),
                })
                .await
                .is_err()
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn a_participant_joins_only_with_the_live_runs_own_ca() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let base = base();
            let dir = base.path().join("run");
            let run = start(&LocalArgs {
                run_dir: dir.clone(),
                issuer: issuer(),
            })
            .await
            .expect("starts");
            let scope = activate(&dir, ca_fd(&run.ca_path)).expect("joins");
            assert_eq!(scope.run, run.run);
            assert_eq!(scope.registrar_origin, run.registrar_origin);
            assert_eq!(scope.relay_url, run.relay_url);
            scope
                .permit_registrar(&run.registrar_origin)
                .expect("own origin");
            assert!(scope.permit_registrar("https://127.0.0.1:1").is_err());
            scope
                .permit_relays(std::slice::from_ref(&run.relay_url))
                .expect("own relay");
            assert!(scope.permit_relays(&[]).is_err());
            assert!(
                scope
                    .permit_relays(&["https://relay.example/".to_owned()])
                    .is_err()
            );
            assert!(
                scope
                    .permit_relays(&[run.relay_url.clone(), "https://relay.example/".to_owned()])
                    .is_err(),
                "a configuration that adds any other relay is refused"
            );

            // Another run's CA is refused by this live supervisor.
            let other = RunAuthority::generate().expect("ca");
            let foreign = base.path().join("foreign.pem");
            std::fs::write(&foreign, other.pem()).expect("pem");
            assert_eq!(
                activate(&dir, ca_fd(&foreign)).err(),
                Some(LocalRefusal::Foreign)
            );
            // A descriptor that is writable, or not a certificate, is not a CA.
            let writable = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&run.ca_path)
                .expect("rw")
                .into_raw_fd();
            assert_eq!(activate(&dir, writable).err(), Some(LocalRefusal::BadCa));
            let junk = base.path().join("junk");
            std::fs::write(&junk, "not a certificate").expect("junk");
            assert_eq!(
                activate(&dir, ca_fd(&junk)).err(),
                Some(LocalRefusal::BadCa)
            );
            let kept = base.path().join("kept.pem");
            std::fs::copy(&run.ca_path, &kept).expect("copy");
            drop(run);
            // The run is gone: its CA copy is stale, never a back door.
            assert_eq!(
                activate(&dir, ca_fd(&kept)).err(),
                Some(LocalRefusal::NotLive)
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[test]
    fn the_flags_come_as_a_pair_and_nothing_is_joined_without_them() {
        assert!(matches!(activate_process(None, None), Ok(None)));
        assert_eq!(
            activate_process(Some(Path::new("/tmp/x")), None).err(),
            Some(LocalRefusal::IncompleteFlags)
        );
        assert_eq!(
            activate_process(None, Some(3)).err(),
            Some(LocalRefusal::IncompleteFlags)
        );
        assert!(process_scope().is_none());
    }

    #[test]
    fn a_flag_outside_a_live_run_is_refused_before_any_network_io() {
        let base = base();
        let missing = base.path().join("never-started");
        let pem = base.path().join("ca.pem");
        std::fs::write(&pem, RunAuthority::generate().expect("ca").pem()).expect("pem");
        assert_eq!(
            activate(&missing, ca_fd(&pem)).err(),
            Some(LocalRefusal::NotLive)
        );
        // A plain file at the control socket's name is not a supervisor.
        let fake = base.path().join("fake");
        std::fs::create_dir(&fake).expect("dir");
        std::fs::write(fake.join("control.sock"), "").expect("file");
        assert_eq!(
            activate(&fake, ca_fd(&pem)).err(),
            Some(LocalRefusal::NotLive)
        );
    }

    // `local_only_pair_uses_fresh_scoped_tls` (component form): the shipped
    // supervisor, registrar, publisher, relay and both client stacks, in one process
    // as one OS user. The installed deployment's witness is a different test on a
    // different host; this proves only the local contract.
    mod scoped_tls {
        use std::collections::HashMap;
        use std::time::Duration;

        use ed25519_dalek::SigningKey;

        use super::*;
        use crate::adapters::iroh::{IrohPeerTransport, RunScope};
        use crate::adapters::pair_client::{PairApi, public_key, testing::drive};
        use crate::adapters::pair_rendezvous::Rendezvous;
        use crate::domain::models::RelayMode;
        use crate::domain::services::pairing::Role;

        fn keys() -> (SigningKey, SigningKey, SigningKey) {
            (
                SigningKey::from_bytes(&[11; 32]),
                SigningKey::from_bytes(&[22; 32]),
                SigningKey::from_bytes(&[33; 32]),
            )
        }

        async fn endpoint(key: &SigningKey, scope: &RunScope) -> IrohPeerTransport {
            IrohPeerTransport::bind_in_run(
                key.to_bytes(),
                HashMap::new(),
                &RelayMode::Configured {
                    urls: vec![scope.relay_url.clone()],
                },
                scope,
            )
            .await
            .expect("an endpoint confined to the run binds")
        }

        /// Whether `transport` establishes an admitted, TLS-verified relay session
        /// within `wait`.
        async fn connects(transport: &IrohPeerTransport, wait: Duration) -> bool {
            let deadline = std::time::Instant::now() + wait;
            while std::time::Instant::now() < deadline {
                if transport.connected_home_relay().is_some() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_relay_carries_no_key_until_both_confirm_then_exactly_the_pair() {
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                let (srv, hq, stranger) = keys();
                let base = base();
                let dir = base.path().join("run");
                let run = start(&LocalArgs {
                    run_dir: dir.clone(),
                    issuer: public_key(&srv),
                })
                .await
                .expect("starts");
                let scope = activate(&dir, ca_fd(&run.ca_path)).expect("joins");
                let confined = scope.run_scope();
                let api = PairApi::new(
                    Rendezvous::new(&scope.registrar_origin, scope.tls.clone(), true)
                        .expect("origin"),
                );

                // Empty roster: nobody is carried, and one confirmation changes nothing.
                let before = endpoint(&srv, &confined).await;
                assert!(
                    !connects(&before, Duration::from_secs(3)).await,
                    "deny before approval"
                );
                let one = drive(&api, &api, &srv, &hq, &[Role::Issuer]).expect("one vote");
                assert_eq!(
                    one.status.publication,
                    crate::adapters::pair_wire::Publication::NotDecided
                );
                assert!(
                    !connects(&before, Duration::from_secs(2)).await,
                    "deny with one vote"
                );
                let roster = run.roster_root.join(".rustain/p2p.json");
                assert_eq!(
                    std::fs::read_to_string(&roster).expect("roster"),
                    "{\"agents\":{}}\n"
                );
                // The one-vote ceremony holds the issuer's only live slot; end it.
                api.cancel(&one.link.ceremony, Role::Issuer, &srv)
                    .expect("cancel");

                // Both confirm.
                let done =
                    drive(&api, &api, &srv, &hq, &[Role::Issuer, Role::Presenter]).expect("pair");
                assert_eq!(done.issuer_words, done.presenter_words);
                assert_eq!(
                    done.status.publication,
                    crate::adapters::pair_wire::Publication::Published
                );

                // Fresh handshakes from both keys now succeed over the verified origin...
                let (srv_endpoint, hq_endpoint) = (
                    endpoint(&srv, &confined).await,
                    endpoint(&hq, &confined).await,
                );
                assert!(
                    connects(&srv_endpoint, Duration::from_secs(10)).await,
                    "srv is carried"
                );
                assert!(
                    connects(&hq_endpoint, Duration::from_secs(10)).await,
                    "hq is carried"
                );
                // ...and a third key is explicitly denied.
                let third = endpoint(&stranger, &confined).await;
                assert!(
                    !connects(&third, Duration::from_secs(4)).await,
                    "a third key is denied"
                );
                assert!(
                    crate::adapters::cli::relay::pair_local::process_scope().is_none(),
                    "nothing process-wide was joined to do any of this"
                );
            })
            .await
            .expect("the test must finish in bounded time");
        }

        fn port_of(url: &str) -> u16 {
            url.trim_end_matches('/')
                .rsplit(':')
                .next()
                .and_then(|port| port.parse().ok())
                .expect("a port in the relay URL")
        }

        async fn eventually(wait: Duration, mut done: impl FnMut() -> bool) -> bool {
            let deadline = std::time::Instant::now() + wait;
            while std::time::Instant::now() < deadline {
                if done() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            done()
        }

        /// Story 26.7 slice 3: a cut ends the relay and nothing else; a restore brings back
        /// the same closed relay on the same ports; neither widens who is admitted.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cut_relay_carries_nobody_and_the_restored_one_is_the_same_closed_relay() {
            tokio::time::timeout(std::time::Duration::from_secs(240), async {
                let (srv, hq, stranger) = keys();
                let base = base();
                let dir = base.path().join("run");
                let lines = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
                let sink = {
                    let lines = Arc::clone(&lines);
                    RefusalReporter::with_sink(Duration::from_millis(50), move |line| {
                        lines.lock().push(line.to_owned());
                    })
                };
                let mut run = start_with(
                    &LocalArgs {
                        run_dir: dir.clone(),
                        issuer: public_key(&srv),
                    },
                    &LocalOptions {
                        reporter: Some(sink),
                    },
                )
                .await
                .expect("starts");
                let scope = activate(&dir, ca_fd(&run.ca_path)).expect("joins");
                let confined = scope.run_scope();
                let api = PairApi::new(
                    Rendezvous::new(&scope.registrar_origin, scope.tls.clone(), true)
                        .expect("origin"),
                );
                drive(&api, &api, &srv, &hq, &[Role::Issuer, Role::Presenter]).expect("pair");
                let roster = run.roster_root.join(".rustain/p2p.json");
                let admitted = std::fs::read(&roster).expect("roster");
                let url = run.relay_url.clone();
                let port = port_of(&url);

                // Serving: the pair is carried; a third key is refused, and the sink hears it.
                let (srv_endpoint, hq_endpoint) = (
                    endpoint(&srv, &confined).await,
                    endpoint(&hq, &confined).await,
                );
                assert!(connects(&srv_endpoint, Duration::from_secs(10)).await);
                assert!(connects(&hq_endpoint, Duration::from_secs(10)).await);
                let third = endpoint(&stranger, &confined).await;
                assert!(!connects(&third, Duration::from_secs(4)).await);
                let stranger_id =
                    crate::domain::models::PeerId::from_public_key(&public_key(&stranger).0)
                        .expect("a peer id");
                assert!(
                    eventually(Duration::from_secs(5), || {
                        lines
                            .lock()
                            .iter()
                            .any(|line| line.contains(stranger_id.as_str()))
                    })
                    .await,
                    "the refusal sink names the third key: {:?}",
                    lines.lock()
                );

                // Cut: nobody listens on the relay's port, the sessions end, even an admitted
                // key cannot start a new one.
                run.cut_relay().await.expect("cut");
                assert!(!run.relay_running().await);
                // A test running beside this one may be handed the freed port for a
                // moment; a relay would keep it.
                assert!(
                    eventually(Duration::from_secs(30), || {
                        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
                    })
                    .await,
                    "the relay's port is closed while it is cut"
                );
                assert!(
                    eventually(Duration::from_secs(30), || {
                        srv_endpoint.connected_home_relay().is_none()
                            && hq_endpoint.connected_home_relay().is_none()
                    })
                    .await,
                    "the sessions through the relay ended"
                );
                let fresh = endpoint(&hq, &confined).await;
                assert!(!connects(&fresh, Duration::from_secs(4)).await);
                assert_eq!(std::fs::read(&roster).expect("roster"), admitted);

                // A restore on a port someone else took refuses, says so once, and moves
                // nothing; the relay stays cut.
                let holder = std::net::TcpListener::bind(("127.0.0.1", port)).expect("the port");
                assert_eq!(
                    run.restore_relay().await.err(),
                    Some(LocalRefusal::RelayNotRestored)
                );
                assert!(!run.relay_running().await);
                drop(holder);

                // The same when only the UDP port is taken: nothing is served on the way,
                // not even for the moments a relay that binds its TCP ports first would.
                let udp_holder =
                    std::net::UdpSocket::bind(("127.0.0.1", run.relay_plan.quic.port()))
                        .expect("the relay's UDP port");
                assert_eq!(
                    run.restore_relay().await.err(),
                    Some(LocalRefusal::RelayNotRestored)
                );
                assert!(!run.relay_running().await);
                // A test running beside this one may be handed the freed port for a
                // moment; a relay would keep it.
                assert!(
                    eventually(Duration::from_secs(30), || {
                        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
                    })
                    .await,
                    "a restore that lost the UDP port served nothing"
                );
                drop(udp_holder);

                // Restore: the same URL, the same ports, the same admission, no new pairing.
                run.restore_relay().await.expect("restore");
                assert!(run.relay_running().await);
                assert_eq!(run.relay_url, url);
                let relay = run.relay_mut().expect("serving");
                assert_eq!(relay.https_addr().map(|addr| addr.port()), Some(port));
                assert!(
                    connects(&fresh, Duration::from_secs(60)).await,
                    "an admitted key is carried again"
                );
                assert!(
                    connects(&srv_endpoint, Duration::from_secs(60)).await,
                    "an endpoint that lost its session reconnects by itself"
                );
                assert!(connects(&hq_endpoint, Duration::from_secs(60)).await);
                assert_eq!(
                    std::fs::read(&roster).expect("roster"),
                    admitted,
                    "a cut and a restore never change who is admitted"
                );
                let again = endpoint(&stranger, &confined).await;
                assert!(
                    !connects(&again, Duration::from_secs(4)).await,
                    "the restored relay is as closed as before"
                );
            })
            .await
            .expect("the test must finish in bounded time");
        }

        /// A cut whose future is dropped after one poll still ends every session: the stop
        /// runs in a task of its own, and the next cut waits for it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cut_that_is_dropped_after_one_poll_still_ends_every_session() {
            tokio::time::timeout(std::time::Duration::from_secs(240), async {
                let (srv, hq, _) = keys();
                let base = base();
                let dir = base.path().join("run");
                let mut run = start(&LocalArgs {
                    run_dir: dir.clone(),
                    issuer: public_key(&srv),
                })
                .await
                .expect("starts");
                let scope = activate(&dir, ca_fd(&run.ca_path)).expect("joins");
                let confined = scope.run_scope();
                let api = PairApi::new(
                    Rendezvous::new(&scope.registrar_origin, scope.tls.clone(), true)
                        .expect("origin"),
                );
                drive(&api, &api, &srv, &hq, &[Role::Issuer, Role::Presenter]).expect("pair");
                let port = port_of(&run.relay_url);
                let (srv_endpoint, hq_endpoint) = (
                    endpoint(&srv, &confined).await,
                    endpoint(&hq, &confined).await,
                );
                assert!(connects(&srv_endpoint, Duration::from_secs(10)).await);
                assert!(connects(&hq_endpoint, Duration::from_secs(10)).await);

                {
                    let cut = run.cut_relay();
                    tokio::pin!(cut);
                    // One poll, then the caller has something else to do and drops it.
                    tokio::select! {
                        biased;
                        _ = &mut cut => {}
                        () = std::future::ready(()) => {}
                    }
                }
                assert!(
                    eventually(Duration::from_secs(30), || {
                        srv_endpoint.connected_home_relay().is_none()
                            && hq_endpoint.connected_home_relay().is_none()
                    })
                    .await,
                    "a dropped cut left the pair connected"
                );
                assert!(
                    eventually(Duration::from_secs(30), || {
                        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
                    })
                    .await
                );
                // The next cut waits for that stop and answers for it; a restore then works.
                run.cut_relay()
                    .await
                    .expect("the stop that was left running");
                run.restore_relay().await.expect("restore");
                assert!(connects(&srv_endpoint, Duration::from_secs(60)).await);
                assert!(connects(&hq_endpoint, Duration::from_secs(60)).await);
            })
            .await
            .expect("the test must finish in bounded time");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn each_tls_boundary_refuses_an_untrusted_ca_and_a_certificate_for_another_name() {
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                let (srv, _, _) = keys();
                let base = base();
                let dir = base.path().join("run");
                let run = start(&LocalArgs {
                    run_dir: dir.clone(),
                    issuer: public_key(&srv),
                })
                .await
                .expect("starts");
                // Admit srv in this run's roster with the same writer a manual `peer add`
                // uses (this test is about TLS, not about who may write the roster).
                let roster_root = run.roster_root.clone();
                let srv_pin = crate::domain::models::PinnedKey::parse(
                    "EdDSA",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                        public_key(&srv).0,
                    ),
                    None,
                )
                .expect("pin");
                crate::adapters::peer_authority::raw::p2p_config::pin_peer_in_workspace_config(
                    &crate::infrastructure::paths::workspace_p2p_config_path(&roster_root),
                    "srv",
                    &srv_pin,
                )
                .expect("pin srv");
                let authority = RunAuthority::generate().expect("ca");
                let good = crate::adapters::relay_server::spawn_scoped_relay_at(
                    &roster_root,
                    authority
                        .issue(std::net::Ipv4Addr::LOCALHOST.into())
                        .expect("leaf")
                        .relay_server_config()
                        .expect("config"),
                    &ScopedRelay::default(),
                )
                .await
                .expect("relay with the right name");
                let wrong_name = crate::adapters::relay_server::spawn_scoped_relay_at(
                    &roster_root,
                    authority
                        .issue(std::net::Ipv4Addr::new(127, 0, 0, 2).into())
                        .expect("leaf")
                        .relay_server_config()
                        .expect("config"),
                    &ScopedRelay::default(),
                )
                .await
                .expect("relay with another name");
                let url = |server: &iroh_relay::server::Server| {
                    format!(
                        "https://127.0.0.1:{}/",
                        server.https_addr().expect("tls").port()
                    )
                };
                let trusting = |relay_url: String, who: &RunAuthority| RunScope {
                    relay_url,
                    ca: TlsScope::Local {
                        ca_der: who.der().to_vec(),
                    }
                    .iroh_ca_config(),
                };
                // Positive control: same CA, right name, admitted key.
                let control = endpoint(&srv, &trusting(url(&good), &authority)).await;
                // If this control does not connect, the refusals below prove nothing.
                let admitted = connects(&control, Duration::from_secs(10)).await;
                // Wrong SAN from the trusted CA, and the right name from an untrusted CA.
                let wrong_san = endpoint(&srv, &trusting(url(&wrong_name), &authority)).await;
                let other_ca = RunAuthority::generate().expect("other ca");
                let unknown_ca = endpoint(&srv, &trusting(url(&good), &other_ca)).await;
                let refused_name = connects(&wrong_san, Duration::from_secs(4)).await;
                let refused_ca = connects(&unknown_ca, Duration::from_secs(4)).await;
                assert!(
                    admitted,
                    "positive control: verified TLS and an admitted key connect"
                );
                assert!(
                    !refused_name,
                    "a certificate for another name is refused by the relay client"
                );
                assert!(!refused_ca, "an unknown CA is refused by the relay client");
                drop(run);
            })
            .await
            .expect("the test must finish in bounded time");
        }
    }

    #[test]
    fn loopback_origins_are_the_only_origins_a_supervisor_can_vouch_for() {
        assert!(is_loopback_origin("https://127.0.0.1:8443"));
        assert!(is_loopback_origin("https://127.0.0.1:8443/"));
        for bad in [
            "https://0.0.0.0:1",
            "https://192.168.1.2:1",
            "http://127.0.0.1:1",
            "https://localhost:1",
            "https://127.0.0.1",
            "https://u@127.0.0.1:1",
        ] {
            assert!(!is_loopback_origin(bad), "{bad}");
        }
        let _ = pair_publish::MAX_LINE;
    }
}
