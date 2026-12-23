//! The bounded HTTPS rendezvous: the registrar's listener and the endpoint's
//! requester (Story 26.2, ADR-26-2-01 §§2–3).
//!
//! Both halves are deliberately small and blocking. A pairing is a handful of
//! short requests, and a blocking socket with a hard deadline is the easiest thing
//! to bound exactly: every read re-arms its timeout from one absolute deadline,
//! and every phase has its own counter that the others cannot drain.
//!
//! # Server
//!
//! One request per connection, `POST` to an exact [`Route`] path, a `Content-Length`
//! body of at most [`MAX_BODY`] bytes, no `Transfer-Encoding`, no `Expect`, no
//! upgrade, no keep-alive. The connection answers or closes; it never redirects,
//! proxies or fetches anything.
//!
//! * **Pre-auth work is bounded twice**: at most [`MAX_PREAUTH`] connections between
//!   `accept` and a fully parsed request, each for at most [`PREAUTH_DEADLINE`] in
//!   total (not per read), and at most [`ADMIT_PER_SECOND`] new connections per
//!   second overall, decided before any handshake. No per-address table exists to
//!   grow.
//! * **Authenticated participants have their own slots**: a request that parsed is
//!   handled under a counter for its class, separate from the pre-auth one, so a
//!   flood of half-open connections cannot starve a vote.
//!
//! # Client
//!
//! One origin, `https` only, no redirect followed, no proxy, certificate chain,
//! validity and **name** verified through the caller's [`TlsScope`]. The resolved
//! addresses are checked at dial time (so a name that re-resolves to a private
//! address is caught); only an origin the caller has explicitly provisioned may be
//! private.

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::adapters::pair_tls::TlsScope;
use crate::adapters::pair_wire::{ErrorReply, MAX_BODY, MAX_HEAD, Route, canonical_origin};

/// Connections between `accept` and a parsed request.
pub const MAX_PREAUTH: usize = 8;
/// The whole pre-auth budget of one connection: handshake, head and body.
pub const PREAUTH_DEADLINE: Duration = Duration::from_secs(5);
/// New connections admitted per second, before any handshake.
pub const ADMIT_PER_SECOND: u32 = 32;
/// Concurrent mint and claim handlers.
pub const MAX_PUBLIC_HANDLERS: usize = 8;
/// Concurrent handlers for commit, reveal, vote, status and cancel.
pub const MAX_PARTICIPANT_HANDLERS: usize = 32;
/// How long a handler may take to answer once its request parsed.
const HANDLER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How a registrar answers one parsed request.
pub trait Handler: Send + Sync + 'static {
    /// A status code and a JSON body (at most [`MAX_BODY`] bytes).
    fn handle(&self, route: Route, body: &[u8]) -> (u16, Vec<u8>);

    /// Whether this participant-route request comes from somebody a live ceremony
    /// knows (a real ceremony, and where the route carries a signature, a valid
    /// one). Only those draw on the capacity reserved for participants; the rest
    /// share the public pool, so unverified traffic cannot starve a ceremony in
    /// progress. A handler with no notion of participants says yes.
    fn is_participant(&self, _route: Route, _body: &[u8]) -> bool {
        true
    }
}

/// A counter that cannot go below zero and refuses past its cap.
struct Slots {
    cap: usize,
    used: AtomicUsize,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    const fn new(cap: usize) -> Self {
        Self {
            cap,
            used: AtomicUsize::new(0),
        }
    }

    fn take(&self) -> Option<Slot<'_>> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < self.cap).then_some(used + 1)
            })
            .ok()
            .map(|_| Slot(self))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Admit at most [`ADMIT_PER_SECOND`] connections in any one-second window.
struct Admission {
    window: parking_lot::Mutex<(Instant, u32)>,
}

impl Admission {
    fn admit(&self) -> bool {
        let mut window = self.window.lock();
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (Instant::now(), 0);
        }
        if window.1 >= ADMIT_PER_SECOND {
            return false;
        }
        window.1 += 1;
        true
    }
}

struct Shared {
    preauth_deadline: Duration,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: Arc<dyn Handler>,
    preauth: Arc<Slots>,
    public: Slots,
    participant: Slots,
    admission: Admission,
}

/// A running listener. Dropping it stops accepting.
pub struct ServerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    /// Where it listens.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the blocked `accept`.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Serve `handler` on `listener`, with TLS when `tls` is given. Plain mode is for
/// a listener the operator's TLS terminator forwards to, so the caller must have
/// bound loopback.
pub fn serve(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: Arc<dyn Handler>,
) -> std::io::Result<ServerHandle> {
    serve_with_deadline(listener, tls, handler, PREAUTH_DEADLINE)
}

/// [`serve`] with an explicit pre-auth deadline (tests shorten it).
pub fn serve_with_deadline(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: Arc<dyn Handler>,
    preauth_deadline: Duration,
) -> std::io::Result<ServerHandle> {
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Shared {
        preauth_deadline,
        tls,
        handler,
        preauth: Arc::new(Slots::new(MAX_PREAUTH)),
        public: Slots::new(MAX_PUBLIC_HANDLERS),
        participant: Slots::new(MAX_PARTICIPANT_HANDLERS),
        admission: Admission {
            window: parking_lot::Mutex::new((Instant::now(), 0)),
        },
    });
    let flag = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("pair-registrar-accept".to_owned())
        .spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::Acquire) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                // Fail closed on overload, before any expensive work.
                if !shared.admission.admit() {
                    continue;
                }
                let shared = Arc::clone(&shared);
                // A refused spawn drops the stream: overload closes, never queues.
                let _ = std::thread::Builder::new()
                    .name("pair-registrar-conn".to_owned())
                    .spawn(move || connection(&shared, stream));
            }
        })?;
    Ok(ServerHandle {
        addr,
        stop,
        thread: Some(thread),
    })
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

/// A socket whose **every** read and write is bounded by one absolute deadline.
///
/// The TLS layer performs many transport reads and writes inside one `read` call
/// while it completes the handshake; arming a timeout once per outer call would
/// restart the clock for each of them. Bounding the transport itself makes the
/// five seconds a hard total.
struct DeadlineIo {
    tcp: TcpStream,
    deadline: Instant,
}

impl DeadlineIo {
    fn left(&self) -> std::io::Result<Duration> {
        remaining(self.deadline)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline"))
    }
}

impl std::io::Read for DeadlineIo {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        self.tcp.set_read_timeout(Some(self.left()?))?;
        self.tcp.read(into)
    }
}

impl std::io::Write for DeadlineIo {
    fn write(&mut self, from: &[u8]) -> std::io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.left()?))?;
        self.tcp.write(from)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.set_write_timeout(Some(self.left()?))?;
        self.tcp.flush()
    }
}

/// Reads bounded by one absolute deadline.
struct Bounded<'a, S: std::io::Read> {
    stream: &'a mut S,
    socket: &'a TcpStream,
    deadline: Instant,
}

impl<S: std::io::Read> Bounded<'_, S> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let left = remaining(self.deadline)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline"))?;
        self.socket.set_read_timeout(Some(left))?;
        self.stream.read(into)
    }
}

enum Parsed {
    Request(Route, Vec<u8>),
    /// Answer this status with no body detail and close.
    Reject(u16),
    /// Close without a word.
    Drop,
}

fn find_head_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_request<S: std::io::Read>(reader: &mut Bounded<'_, S>) -> Parsed {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0_u8; 512];
    let end = loop {
        if let Some(end) = find_head_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEAD {
            return Parsed::Reject(431);
        }
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => return Parsed::Drop,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    };
    let Ok(head) = std::str::from_utf8(&buffer[..end]) else {
        return Parsed::Reject(400);
    };
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Parsed::Reject(400);
    };
    let mut fields = request_line.split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Parsed::Reject(400);
    };
    let Some(route) = Route::from_path(path) else {
        return Parsed::Reject(404);
    };
    if method != "POST" {
        return Parsed::Reject(405);
    }
    let mut length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Parsed::Reject(400);
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                if length.is_some() {
                    return Parsed::Reject(400);
                }
                let Ok(parsed) = value.trim().parse::<usize>() else {
                    return Parsed::Reject(400);
                };
                if parsed > MAX_BODY {
                    return Parsed::Reject(413);
                }
                length = Some(parsed);
            }
            // Anything that changes how the body is framed or the connection is
            // used is refused rather than interpreted.
            "transfer-encoding" | "expect" | "upgrade" | "content-encoding" => {
                return Parsed::Reject(400);
            }
            _ => {}
        }
    }
    let Some(length) = length else {
        return Parsed::Reject(411);
    };
    let mut body = buffer[end + 4..].to_vec();
    if body.len() > length {
        return Parsed::Reject(400);
    }
    while body.len() < length {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => return Parsed::Drop,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
        if body.len() > length {
            return Parsed::Reject(400);
        }
    }
    Parsed::Request(route, body)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn respond(stream: &mut impl std::io::Write, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn connection(shared: &Shared, tcp: TcpStream) {
    let Some(slot) = shared.preauth.take() else {
        return;
    };
    let deadline = Instant::now() + shared.preauth_deadline;
    let _ = tcp.set_nodelay(true);
    let Ok(socket) = tcp.try_clone() else { return };
    match &shared.tls {
        Some(config) => {
            let Ok(connection) = rustls::ServerConnection::new(Arc::clone(config)) else {
                return;
            };
            // The handshake runs inside the first reads, under the same absolute
            // deadline as the head and body.
            let mut stream = rustls::StreamOwned::new(connection, DeadlineIo { tcp, deadline });
            let parsed = parse_request(&mut Bounded {
                stream: &mut stream,
                socket: &socket,
                deadline,
            });
            finish(shared, parsed, slot, &socket, |status, body| {
                let _ = socket.set_write_timeout(Some(HANDLER_WRITE_TIMEOUT));
                // The answer has its own short budget on the same bounded socket.
                stream.sock.deadline = Instant::now() + HANDLER_WRITE_TIMEOUT;
                respond(&mut stream, status, body);
                stream.conn.send_close_notify();
                let _ = stream.flush();
            });
        }
        None => {
            let mut tcp = tcp;
            let parsed = parse_request(&mut Bounded {
                stream: &mut tcp,
                socket: &socket,
                deadline,
            });
            finish(shared, parsed, slot, &socket, |status, body| {
                let _ = socket.set_write_timeout(Some(HANDLER_WRITE_TIMEOUT));
                respond(&mut tcp, status, body);
            });
        }
    }
}

/// Answer one parsed request. The pre-auth slot is held until the request has been
/// **classified** and has its handler slot (or was refused): classification takes
/// the registrar's state, so the waiters on it are exactly as many as the pre-auth
/// cap allows, never more.
fn finish(
    shared: &Shared,
    parsed: Parsed,
    slot: Slot<'_>,
    socket: &TcpStream,
    mut answer: impl FnMut(u16, &[u8]),
) {
    match parsed {
        Parsed::Drop => {
            drop(slot);
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        Parsed::Reject(status) => {
            drop(slot);
            answer(status, b"{\"error\":\"bad_request\"}");
        }
        Parsed::Request(route, body) => {
            let class = match route {
                Route::MintChallenge | Route::Mint | Route::Claim => &shared.public,
                _ if shared.handler.is_participant(route, &body) => &shared.participant,
                _ => &shared.public,
            };
            let taken = class.take();
            drop(slot);
            let Some(_slot) = taken else {
                answer(503, b"{\"error\":\"unavailable\"}");
                return;
            };
            let (status, reply) = shared.handler.handle(route, &body);
            answer(status, &reply);
        }
    }
}

// ─── client ─────────────────────────────────────────────────────────────────

/// Why a request did not produce a typed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The origin is not a plain `https` origin.
    BadOrigin,
    /// The host resolves to an address this client will not dial.
    UnsafeDestination(IpAddr),
    /// Connecting, the handshake, or the exchange failed or timed out. The text
    /// carries no secret: it is a transport diagnosis only.
    Transport(String),
    /// The server answered with a redirect. Never followed.
    Redirect,
    /// The server refused with a typed reason.
    Refused {
        /// HTTP status.
        status: u16,
        /// The typed reason.
        reply: ErrorReply,
    },
    /// The answer is not one this client understands.
    Malformed,
}

/// Whether `ip` is somewhere a public rendezvous may legitimately live.
#[must_use]
pub fn is_public_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1])))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_destination(IpAddr::V4(mapped));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// A requester bound to one origin and one trust scope.
#[derive(Clone, Debug)]
pub struct Rendezvous {
    origin: String,
    scope: TlsScope,
    allow_private: bool,
    timeout: Duration,
}

impl Rendezvous {
    /// A requester for `origin` (any non-canonical spelling is refused).
    ///
    /// `allow_private` is true only for an origin the operator provisioned
    /// explicitly (a configured private relay, or a local run's loopback origin);
    /// it never widens to any other address.
    pub fn new(origin: &str, scope: TlsScope, allow_private: bool) -> Result<Self, CallError> {
        let canonical = canonical_origin(origin).ok_or(CallError::BadOrigin)?;
        if canonical != origin {
            return Err(CallError::BadOrigin);
        }
        Ok(Self {
            origin: canonical,
            scope,
            allow_private,
            timeout: Duration::from_secs(10),
        })
    }

    /// The origin this requester talks to.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    fn destination(&self) -> Result<(url::Host<String>, Vec<SocketAddr>), CallError> {
        let url = url::Url::parse(&self.origin).map_err(|_| CallError::BadOrigin)?;
        let host = url.host().ok_or(CallError::BadOrigin)?.to_owned();
        let port = url.port_or_known_default().ok_or(CallError::BadOrigin)?;
        let addrs: Vec<SocketAddr> = match &host {
            url::Host::Ipv4(ip) => vec![SocketAddr::new((*ip).into(), port)],
            url::Host::Ipv6(ip) => vec![SocketAddr::new((*ip).into(), port)],
            url::Host::Domain(name) => (name.as_str(), port)
                .to_socket_addrs()
                .map_err(|error| CallError::Transport(format!("resolving the origin: {error}")))?
                .collect(),
        };
        // Checked on what was actually resolved, at dial time, every time.
        for addr in &addrs {
            if !self.allow_private && !is_public_destination(addr.ip()) {
                return Err(CallError::UnsafeDestination(addr.ip()));
            }
        }
        if addrs.is_empty() {
            return Err(CallError::Transport("the origin has no address".to_owned()));
        }
        Ok((host, addrs))
    }

    /// One typed request and its typed answer.
    pub fn call<Req: Serialize, Rep: DeserializeOwned>(
        &self,
        route: Route,
        request: &Req,
    ) -> Result<Rep, CallError> {
        let body = serde_json::to_vec(request).map_err(|_| CallError::Malformed)?;
        if body.len() > MAX_BODY {
            return Err(CallError::Malformed);
        }
        let (status, reply) = self.exchange(route, &body)?;
        match status {
            200 => serde_json::from_slice(&reply).map_err(|_| CallError::Malformed),
            300..=399 => Err(CallError::Redirect),
            _ => match serde_json::from_slice::<ErrorReply>(&reply) {
                Ok(reply) => Err(CallError::Refused { status, reply }),
                Err(_) => Err(CallError::Malformed),
            },
        }
    }

    fn exchange(&self, route: Route, body: &[u8]) -> Result<(u16, Vec<u8>), CallError> {
        let transport = |error: &dyn std::fmt::Display| CallError::Transport(error.to_string());
        let (host, addrs) = self.destination()?;
        let deadline = Instant::now() + self.timeout;
        let mut last = CallError::Transport("no address answered".to_owned());
        let mut tcp = None;
        for addr in addrs {
            let Some(left) = remaining(deadline) else {
                break;
            };
            match TcpStream::connect_timeout(&addr, left) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last = transport(&error),
            }
        }
        let tcp = tcp.ok_or(last)?;
        let socket = tcp.try_clone().map_err(|error| transport(&error))?;
        let name = match &host {
            url::Host::Ipv4(ip) => rustls::pki_types::ServerName::IpAddress(IpAddr::V4(*ip).into()),
            url::Host::Ipv6(ip) => rustls::pki_types::ServerName::IpAddress(IpAddr::V6(*ip).into()),
            url::Host::Domain(name) => rustls::pki_types::ServerName::try_from(name.clone())
                .map_err(|_| CallError::BadOrigin)?,
        };
        let config = self.scope.rustls_client().map_err(CallError::Transport)?;
        let connection =
            rustls::ClientConnection::new(config, name).map_err(|error| transport(&error))?;
        let mut stream = rustls::StreamOwned::new(connection, tcp);
        let head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            route.path(),
            self.origin.trim_start_matches("https://"),
            body.len()
        );
        let arm = |socket: &TcpStream| -> Result<(), CallError> {
            let left = remaining(deadline)
                .ok_or_else(|| CallError::Transport("the exchange timed out".to_owned()))?;
            socket
                .set_read_timeout(Some(left))
                .and_then(|()| socket.set_write_timeout(Some(left)))
                .map_err(|error| transport(&error))
        };
        arm(&socket)?;
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body))
            .and_then(|()| stream.flush())
            .map_err(|error| transport(&error))?;
        let mut raw = Vec::with_capacity(1024);
        let mut chunk = [0_u8; 1024];
        loop {
            arm(&socket)?;
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                // A server that closes without a TLS close_notify has still
                // delivered what it sent.
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(transport(&error)),
            }
            if raw.len() > MAX_HEAD + MAX_BODY {
                return Err(CallError::Malformed);
            }
        }
        let end = find_head_end(&raw).ok_or(CallError::Malformed)?;
        let head = std::str::from_utf8(&raw[..end]).map_err(|_| CallError::Malformed)?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("HTTP/1.1 "))
            .and_then(|rest| rest.split(' ').next())
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or(CallError::Malformed)?;
        let payload = raw[end + 4..].to_vec();
        if payload.len() > MAX_BODY {
            return Err(CallError::Malformed);
        }
        Ok((status, payload))
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::adapters::pair_tls::RunAuthority;
    use crate::adapters::pair_wire::{ErrorCode, StatusRequest};
    use crate::domain::services::pairing::Hex;

    struct Echo;

    impl Handler for Echo {
        fn handle(&self, route: Route, body: &[u8]) -> (u16, Vec<u8>) {
            match route {
                Route::Status => (200, body.to_vec()),
                Route::Claim => (
                    409,
                    serde_json::to_vec(&ErrorReply {
                        error: ErrorCode::AlreadyUsed,
                        retry_after_secs: None,
                    })
                    .expect("json"),
                ),
                Route::Cancel => (302, b"{}".to_vec()),
                _ => (200, b"{}".to_vec()),
            }
        }
    }

    fn tls_server() -> (ServerHandle, TlsScope) {
        let authority = RunAuthority::generate().expect("ca");
        let identity = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let server = serve(
            listener,
            Some(identity.server_config().expect("config")),
            Arc::new(Echo),
        )
        .expect("serve");
        (
            server,
            TlsScope::Local {
                ca_der: authority.der().to_vec(),
            },
        )
    }

    fn requester(server: &ServerHandle, scope: TlsScope) -> Rendezvous {
        Rendezvous::new(
            &format!("https://127.0.0.1:{}", server.local_addr().port()),
            scope,
            true,
        )
        .expect("origin")
    }

    fn raw(addr: SocketAddr, bytes: &[u8]) -> String {
        let mut tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(8)))
            .expect("timeout");
        let _ = tcp.write_all(bytes);
        let mut out = String::new();
        let _ = tcp.read_to_string(&mut out);
        out
    }

    #[test]
    fn a_typed_request_round_trips_over_verified_tls() {
        let (server, scope) = tls_server();
        let reply: StatusRequest = requester(&server, scope)
            .call(
                Route::Status,
                &StatusRequest {
                    ceremony: Hex([9; 16]),
                    expiry: false,
                },
            )
            .expect("answer");
        assert_eq!(reply.ceremony, Hex([9; 16]));
    }

    #[test]
    fn a_typed_refusal_and_a_redirect_are_distinguished_and_a_redirect_is_never_followed() {
        let (server, scope) = tls_server();
        let rendezvous = requester(&server, scope);
        let refused = rendezvous
            .call::<_, serde_json::Value>(Route::Claim, &serde_json::json!({}))
            .expect_err("refused");
        assert!(matches!(
            refused,
            CallError::Refused { status: 409, reply } if reply.error == ErrorCode::AlreadyUsed
        ));
        assert_eq!(
            rendezvous
                .call::<_, serde_json::Value>(Route::Cancel, &serde_json::json!({}))
                .expect_err("redirect"),
            CallError::Redirect
        );
    }

    #[test]
    fn a_client_that_does_not_trust_the_server_refuses_before_sending_anything() {
        let (server, _) = tls_server();
        let stranger = RunAuthority::generate().expect("other ca");
        let outcome = requester(
            &server,
            TlsScope::Local {
                ca_der: stranger.der().to_vec(),
            },
        )
        .call::<_, serde_json::Value>(Route::Status, &serde_json::json!({}));
        assert!(
            matches!(outcome, Err(CallError::Transport(_))),
            "{outcome:?}"
        );
    }

    #[test]
    fn private_and_loopback_destinations_need_an_explicit_provision() {
        let strict =
            Rendezvous::new("https://127.0.0.1:9", TlsScope::Normal, false).expect("origin");
        assert_eq!(
            strict.call::<_, serde_json::Value>(Route::Status, &serde_json::json!({})),
            Err(CallError::UnsafeDestination(Ipv4Addr::LOCALHOST.into()))
        );
        for ip in [
            "10.1.2.3",
            "192.168.0.9",
            "169.254.169.254",
            "100.64.0.1",
            "0.1.2.3",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public_destination(ip.parse().expect("ip")), "{ip}");
        }
        assert!(is_public_destination("93.184.216.34".parse().expect("ip")));
        assert_eq!(
            Rendezvous::new("http://relay.example", TlsScope::Normal, false).unwrap_err(),
            CallError::BadOrigin
        );
    }

    #[test]
    fn malformed_framing_is_refused_without_reaching_the_handler() {
        let (server, _) = tls_server();
        // Plain bytes into a TLS listener never reach a route.
        let plain = raw(
            server.local_addr(),
            b"POST /pair/v1/status HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert!(!plain.contains("200 OK"), "{plain}");
    }

    #[test]
    fn plain_mode_frames_strictly() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let server = serve(listener, None, Arc::new(Echo)).expect("serve");
        let addr = server.local_addr();
        let post = |path: &str, headers: &str, body: &str| {
            raw(
                addr,
                format!("POST {path} HTTP/1.1\r\n{headers}\r\n{body}").as_bytes(),
            )
        };
        assert!(post("/pair/v1/status", "Content-Length: 2\r\n", "{}").starts_with("HTTP/1.1 200"));
        assert!(post("/pair/v1/status", "", "").starts_with("HTTP/1.1 411"));
        assert!(
            post("/pair/v1/status", "Content-Length: 99999\r\n", "").starts_with("HTTP/1.1 413")
        );
        assert!(
            post(
                "/pair/v1/status",
                "Content-Length: 2\r\nTransfer-Encoding: chunked\r\n",
                "{}"
            )
            .starts_with("HTTP/1.1 400")
        );
        assert!(
            post(
                "/pair/v1/status",
                "Content-Length: 2\r\nContent-Length: 2\r\n",
                "{}"
            )
            .starts_with("HTTP/1.1 400")
        );
        assert!(post("/pair/v1/other", "Content-Length: 2\r\n", "{}").starts_with("HTTP/1.1 404"));
        assert!(
            post("/pair/v1/status?x=1", "Content-Length: 2\r\n", "{}").starts_with("HTTP/1.1 404")
        );
        assert!(raw(addr, b"GET /pair/v1/status HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
        assert!(
            post("/pair/v1/status", "Content-Length: 2\r\n", "{}extra").starts_with("HTTP/1.1 400")
        );
    }

    #[test]
    fn a_silent_connection_is_cut_at_the_absolute_deadline_and_frees_its_slot() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let server = serve(listener, None, Arc::new(Echo)).expect("serve");
        let started = Instant::now();
        // A trickle that would keep a per-read timeout alive forever.
        let mut tcp = TcpStream::connect(server.local_addr()).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(8)))
            .expect("timeout");
        for _ in 0..4 {
            let _ = tcp.write_all(b"P");
            std::thread::sleep(Duration::from_millis(1500));
        }
        let mut sink = Vec::new();
        let _ = tcp.read_to_end(&mut sink);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "cut within the pre-auth deadline"
        );
        let ok = raw(
            server.local_addr(),
            b"POST /pair/v1/status HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    }

    /// SEC-A09: a TLS handshake that trickles in is cut at the absolute deadline;
    /// the clock does not restart for each transport read inside one handshake.
    #[test]
    fn a_trickled_tls_handshake_is_cut_at_the_absolute_deadline() {
        let authority = RunAuthority::generate().expect("ca");
        let identity = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let server = serve_with_deadline(
            listener,
            Some(identity.server_config().expect("config")),
            Arc::new(Echo),
            Duration::from_secs(2),
        )
        .expect("serve");
        let started = Instant::now();
        let mut tcp = TcpStream::connect(server.local_addr()).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(12)))
            .expect("timeout");
        // When does the server let go? (Measured on its own thread, not on the
        // trickle loop below.)
        let watcher = {
            let mut reader = tcp.try_clone().expect("clone");
            std::thread::spawn(move || {
                let mut sink = Vec::new();
                let _ = reader.read_to_end(&mut sink);
                started.elapsed()
            })
        };
        // A handshake record header promising 12 KiB, then one byte every 700 ms:
        // each transport read finishes well inside a restarted two-second timer.
        let _ = tcp.write_all(&[0x16, 0x03, 0x01, 0x30, 0x00]);
        for _ in 0..8 {
            let _ = tcp.write_all(b"x");
            std::thread::sleep(Duration::from_millis(700));
        }
        let cut_after = watcher.join().expect("join");
        assert!(
            cut_after < Duration::from_millis(3500),
            "the handshake outlived the absolute deadline: {cut_after:?}"
        );
    }

    /// CE-07 / SEC-A08: a request nobody in a ceremony could have made does not
    /// draw on the participants' capacity.
    #[test]
    fn unverified_participant_traffic_cannot_take_a_participants_slot() {
        struct Gate(AtomicBool);
        impl Handler for Gate {
            fn handle(&self, _route: Route, _body: &[u8]) -> (u16, Vec<u8>) {
                (200, b"{}".to_vec())
            }
            fn is_participant(&self, _route: Route, body: &[u8]) -> bool {
                self.0.load(Ordering::Acquire) && body == b"{\"known\":1}"
            }
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let handler = Arc::new(Gate(AtomicBool::new(true)));
        let server = serve(listener, None, handler).expect("serve");
        let shared = Shared {
            preauth_deadline: PREAUTH_DEADLINE,
            tls: None,
            handler: Arc::new(Gate(AtomicBool::new(true))),
            preauth: Arc::new(Slots::new(1)),
            public: Slots::new(1),
            participant: Slots::new(1),
            admission: Admission {
                window: parking_lot::Mutex::new((Instant::now(), 0)),
            },
        };
        // The participant pool is held by a real participant.
        let _held = shared.participant.take().expect("participant slot");
        let verdict = |route, body: &[u8]| {
            let mut answered = None;
            finish(
                &shared,
                Parsed::Request(route, body.to_vec()),
                shared.preauth.take().expect("pre-auth slot"),
                &TcpStream::connect(server.local_addr()).expect("socket"),
                |status, _| answered = Some(status),
            );
            answered
        };
        // Unverified: goes to the public pool, which is free, so it is served...
        assert_eq!(verdict(Route::Vote, b"junk"), Some(200));
        // ...and it never needed (nor could it have exhausted) the participant pool.
        let _public_held = shared.public.take().expect("public slot");
        assert_eq!(
            verdict(Route::Vote, b"junk"),
            Some(503),
            "unverified traffic is limited by the public pool alone"
        );
        // A verified participant still finds only its own pool: full here, so 503.
        assert_eq!(verdict(Route::Vote, b"{\"known\":1}"), Some(503));
        drop(_held);
        assert_eq!(verdict(Route::Vote, b"{\"known\":1}"), Some(200));
    }

    /// SEC-A08 round 2: a request waiting to be classified still holds its pre-auth
    /// slot, so classifiers are bounded by the pre-auth cap.
    #[test]
    fn a_request_keeps_its_preauth_slot_while_it_is_being_classified() {
        struct Probe(Arc<Slots>, AtomicBool);
        impl Handler for Probe {
            fn handle(&self, _route: Route, _body: &[u8]) -> (u16, Vec<u8>) {
                (200, b"{}".to_vec())
            }
            fn is_participant(&self, _route: Route, _body: &[u8]) -> bool {
                // The only pre-auth slot is this very request's: none is free.
                self.1.store(self.0.take().is_none(), Ordering::SeqCst);
                true
            }
        }
        let preauth = Arc::new(Slots::new(1));
        let handler = Arc::new(Probe(Arc::clone(&preauth), AtomicBool::new(false)));
        let shared = Shared {
            preauth_deadline: PREAUTH_DEADLINE,
            tls: None,
            handler: handler.clone(),
            preauth: Arc::clone(&preauth),
            public: Slots::new(1),
            participant: Slots::new(1),
            admission: Admission {
                window: parking_lot::Mutex::new((Instant::now(), 0)),
            },
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let socket = TcpStream::connect(listener.local_addr().expect("addr")).expect("socket");
        let mut status = None;
        finish(
            &shared,
            Parsed::Request(Route::Vote, b"{}".to_vec()),
            preauth.take().expect("slot"),
            &socket,
            |code, _| status = Some(code),
        );
        assert_eq!(status, Some(200));
        assert!(
            handler.1.load(Ordering::SeqCst),
            "the pre-auth slot was released before classification"
        );
        assert!(preauth.take().is_some(), "and returned afterwards");
    }

    #[test]
    fn at_most_thirty_two_connections_per_second_are_even_handshaken() {
        let admission = Admission {
            window: parking_lot::Mutex::new((Instant::now(), 0)),
        };
        let admitted = (0..100).filter(|_| admission.admit()).count();
        assert_eq!(admitted, ADMIT_PER_SECOND as usize);
    }

    #[test]
    fn slots_are_capped_and_returned() {
        let slots = Slots::new(2);
        let first = slots.take().expect("one");
        let _second = slots.take().expect("two");
        assert!(slots.take().is_none());
        drop(first);
        assert!(slots.take().is_some());
    }
}
