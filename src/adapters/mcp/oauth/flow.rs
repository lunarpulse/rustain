//! The sign-in transaction: credential-free discovery against the approved pair,
//! one expiring attempt bound to issuer, client, exact redirect, a fresh state
//! and an independent S256 verifier, a local-only bound callback listener, a
//! protected browser handoff, and publication by compare-and-replace
//! (ADR-23-11-01 A4 / R2-04..R2-07, second-R2 handoff, listener bounds and
//! initial-grant publication).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

use super::Refusal;
use super::approval::{Approval, IssMode};
use super::net;
use super::refresh::now;
use super::store::{Grant, GrantStatus, LEASE_WAIT, Store};
use super::wire::{self, IssuerMetadata, ResourceMetadata, TokenOutcome};

/// Per-login ceilings (second-R2 aggregate listener bounds).
const MAX_CONNECTIONS: usize = 4;
const MAX_REQUEST_BYTES: usize = 4096;
const HEADER_DEADLINE: Duration = Duration::from_secs(2);
const MAX_CODE_LEN: usize = 1024;

/// How an authorization URL reaches a trusted browser.
#[async_trait::async_trait]
pub(crate) trait Handoff: Send + Sync {
    async fn launch(&self, url: &str) -> Result<(), Refusal>;
}

/// The operator-trusted handoff program named by the approval: an absolute,
/// non-writable executable started with an empty environment (plus a short,
/// caller-supplied platform allowlist), `/` as working directory, no
/// arguments and no inherited descriptors. The URL travels on its stdin, never
/// in a process argument another local user could read.
pub(crate) struct ProgramHandoff {
    program: std::path::PathBuf,
    platform_env: Vec<(String, String)>,
}

impl ProgramHandoff {
    pub(crate) fn new(program: std::path::PathBuf, platform_env: Vec<(String, String)>) -> Self {
        Self {
            program,
            platform_env,
        }
    }
}

#[async_trait::async_trait]
impl Handoff for ProgramHandoff {
    async fn launch(&self, url: &str) -> Result<(), Refusal> {
        super::fsx::trusted_executable(&self.program)?;
        let mut command = tokio::process::Command::new(&self.program);
        command
            .env_clear()
            .envs(self.platform_env.iter().map(|(k, v)| (k, v)))
            .current_dir("/")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        crate::adapters::child_env::new_session(&mut command);
        let mut child = command.spawn().map_err(|_| Refusal::Handoff)?;
        let mut stdin = child.stdin.take().ok_or(Refusal::Handoff)?;
        let line = format!("{url}\n");
        if stdin.write_all(line.as_bytes()).await.is_err() {
            return Err(Refusal::Handoff);
        }
        drop(stdin);
        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(_) => Err(Refusal::Handoff),
            // A launcher that stays alive (a browser) has been handed the URL.
            Err(_) => Ok(()),
        }
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    bytes.zeroize();
    token
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Credential-free discovery: the approved endpoints are the only authority;
/// what the peer publishes must match them exactly.
pub(crate) async fn discover(
    client: &reqwest13::Client,
    approval: &Approval,
) -> Result<(), Refusal> {
    let prm: ResourceMetadata =
        serde_json::from_slice(&wire::fetch_json(client, &approval.prm_url).await?)
            .map_err(|_| Refusal::PeerInput)?;
    if prm.resource != approval.resource.as_str()
        || !prm
            .authorization_servers
            .iter()
            .any(|server| server == approval.issuer.as_str())
        || prm.authorization_servers.len() > 8
    {
        return Err(Refusal::PeerInput);
    }
    if let Some(supported) = &prm.scopes_supported
        && !approval
            .scopes
            .iter()
            .all(|scope| supported.iter().any(|s| s == scope))
    {
        return Err(Refusal::PeerInput);
    }
    let metadata: IssuerMetadata =
        serde_json::from_slice(&wire::fetch_json(client, &approval.issuer_metadata_url).await?)
            .map_err(|_| Refusal::PeerInput)?;
    let advertised = metadata
        .authorization_response_iss_parameter_supported
        .unwrap_or(false);
    if metadata.issuer != approval.issuer.as_str()
        || metadata.authorization_endpoint != approval.authorization_endpoint.as_str()
        || metadata.token_endpoint != approval.token_endpoint.as_str()
        || !metadata
            .code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256")
        || !metadata
            .token_endpoint_auth_methods_supported
            .iter()
            .any(|m| m == "none")
        || advertised != (approval.iss_mode == IssMode::Advertised)
    {
        return Err(Refusal::PeerInput);
    }
    Ok(())
}

enum Callback {
    Code(String),
    Denied,
    Mismatch,
}

enum Verdict {
    /// Not a valid callback for this attempt: answer and keep waiting.
    Ignore,
    /// A valid, matched callback: consume it.
    Take(Callback),
}

fn judge(target: &str, approval: &Approval, expected_state: &str) -> Verdict {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != approval.redirect_path || query.len() > 2048 {
        return Verdict::Ignore;
    }
    let mut state = None;
    let mut code = None;
    let mut error = None;
    let mut iss = None;
    let mut count = 0usize;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        count += 1;
        if count > 12 {
            return Verdict::Ignore;
        }
        let slot = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            "iss" => &mut iss,
            "error_description" | "error_uri" => continue,
            _ => return Verdict::Ignore,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Verdict::Ignore;
        }
    }
    let Some(state) = state else {
        return Verdict::Ignore;
    };
    if !constant_time_eq(state.as_bytes(), expected_state.as_bytes()) {
        return Verdict::Ignore;
    }
    // A matched attempt from here on: a bad issuer response terminates it.
    match (approval.iss_mode, iss) {
        (IssMode::Advertised, Some(value)) if value == approval.issuer.as_str() => {}
        (IssMode::Advertised, _) => return Verdict::Take(Callback::Mismatch),
        (IssMode::Absent, Some(_)) => return Verdict::Take(Callback::Mismatch),
        (IssMode::Absent, None) => {}
    }
    match (code, error) {
        (_, Some(_)) => Verdict::Take(Callback::Denied),
        (Some(code), None) if net::valid_token(&code) && code.len() <= MAX_CODE_LEN => {
            Verdict::Take(Callback::Code(code))
        }
        _ => Verdict::Take(Callback::Mismatch),
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    let read = async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if buffer.len() > MAX_REQUEST_BYTES {
                return None;
            }
            if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(());
            }
        }
    };
    tokio::time::timeout(HEADER_DEADLINE, read).await.ok()??;
    let text = std::str::from_utf8(&buffer).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if method != "GET" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let mut host = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim().to_owned()).is_some() {
            return None;
        }
    }
    Some((target.to_owned(), host?))
}

async fn respond(stream: &mut TcpStream, code: u16, text: &str) {
    let head = format!(
        "HTTP/1.1 {code} {text}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn wait_for_callback(
    listener: TcpListener,
    approval: Arc<Approval>,
    state: Arc<String>,
    port: u16,
    cancel: CancellationToken,
    deadline: Duration,
) -> Result<Callback, Refusal> {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Callback>(1);
    let expected_host = format!("127.0.0.1:{port}");
    let accept = async {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                // A persistent accept error (descriptor exhaustion) must not spin.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            // Reserve capacity before allocating a handler; excess sockets are
            // closed at once and never consume the attempt.
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                drop(stream);
                continue;
            };
            let approval = Arc::clone(&approval);
            let state = Arc::clone(&state);
            let tx = tx.clone();
            let expected_host = expected_host.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let Some((target, host)) = read_request(&mut stream).await else {
                    respond(&mut stream, 400, "Bad Request").await;
                    return;
                };
                if host != expected_host {
                    respond(&mut stream, 400, "Bad Request").await;
                    return;
                }
                match judge(&target, &approval, &state) {
                    Verdict::Ignore => respond(&mut stream, 400, "Bad Request").await,
                    Verdict::Take(result) => {
                        if tx.try_send(result).is_ok() {
                            respond(
                                &mut stream,
                                200,
                                "Sign-in received. You can close this window.",
                            )
                            .await;
                        } else {
                            respond(&mut stream, 400, "Bad Request").await;
                        }
                    }
                }
            });
        }
    };
    tokio::select! {
        _ = accept => Err(Refusal::Internal),
        result = rx.recv() => result.ok_or(Refusal::Internal),
        _ = cancel.cancelled() => Err(Refusal::Cancelled),
        _ = tokio::time::sleep(deadline) => Err(Refusal::Timeout),
    }
    // The listener and every handler drop here: late callbacks and port reuse
    // cannot complete another attempt.
}

/// Run one sign-in for `approval`. `recheck` re-proves the effective authority
/// immediately before publication.
pub(crate) async fn login(
    store: &Store,
    approval: &Approval,
    revision: &str,
    anchor: &[reqwest13::Certificate],
    handoff: &dyn Handoff,
    cancel: CancellationToken,
    deadline: Duration,
    recheck: &(dyn Fn() -> Result<(), Refusal> + Sync),
) -> Result<(), Refusal> {
    let client = net::anchored_client(anchor)?;
    discover(&client, approval).await?;

    let key = approval.grant_key();
    // Snapshot the grant version (or its expected absence) at login start.
    let expected = store.read(&key)?.map(|grant| grant.generation);

    let mut verifier = random_token();
    let state = Arc::new(random_token());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Refusal::Internal)?;
    let port = listener.local_addr().map_err(|_| Refusal::Internal)?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{}", approval.redirect_path);
    let scope = approval.scope_string();
    let mut authorization = approval.authorization_endpoint.url().clone();
    authorization
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &approval.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", &scope)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("resource", approval.resource.as_str());

    let started = tokio::time::Instant::now();
    let waiter = tokio::spawn(wait_for_callback(
        listener,
        Arc::new(approval.clone()),
        Arc::clone(&state),
        port,
        cancel.clone(),
        deadline,
    ));
    // A failed launch closes the listener and invalidates the attempt.
    if let Err(refusal) = handoff.launch(authorization.as_str()).await {
        waiter.abort();
        verifier.zeroize();
        return Err(refusal);
    }
    let callback = waiter.await.map_err(|_| Refusal::Internal)??;
    let mut code = match callback {
        Callback::Code(code) => code,
        Callback::Denied => {
            verifier.zeroize();
            return Err(Refusal::Denied);
        }
        Callback::Mismatch => {
            verifier.zeroize();
            return Err(Refusal::Mismatch);
        }
    };

    // Revalidate the protected authority before the code and verifier leave.
    if cancel.is_cancelled() || started.elapsed() >= deadline {
        code.zeroize();
        verifier.zeroize();
        return Err(Refusal::Cancelled);
    }
    if let Err(refusal) = recheck() {
        code.zeroize();
        verifier.zeroize();
        return Err(refusal);
    }
    let outcome = wire::token_request(
        &client,
        &approval.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("client_id", &approval.client_id),
            ("code_verifier", &verifier),
            ("resource", approval.resource.as_str()),
        ],
    )
    .await;
    code.zeroize();
    verifier.zeroize();
    let TokenOutcome::Success(token) = outcome else {
        return Err(Refusal::Denied);
    };
    let Some(granted_scope) = wire::scope_within(token.scope.as_deref(), &approval.scopes) else {
        return Err(Refusal::Denied);
    };

    // Publication: same lease as refresh; recheck the live attempt, the
    // authority and the expected grant version, then compare-and-replace.
    let lease = store.lease(&key, LEASE_WAIT).await?;
    if cancel.is_cancelled() || started.elapsed() >= deadline {
        return Err(Refusal::Cancelled);
    }
    recheck()?;
    let mut grant = Grant::new(&key, GrantStatus::Active);
    grant.access_token = token.access_token.clone();
    grant.expires_at = now() + token.expires_in;
    // A refresh token is kept only for a pair qualified for refresh.
    grant.refresh_token = token.refresh_token.clone().filter(|_| approval.refresh);
    grant.scope = granted_scope;
    grant.authority = revision.to_owned();
    store.cas(&lease, expected, grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = "state-value-0123456789";

    struct Listening {
        port: u16,
        cancel: CancellationToken,
        waiter: tokio::task::JoinHandle<Result<Callback, Refusal>>,
    }

    async fn listen(mode: IssMode, deadline: Duration) -> Listening {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let waiter = tokio::spawn(wait_for_callback(
            listener,
            Arc::new(Approval::for_tests(mode)),
            Arc::new(STATE.to_owned()),
            port,
            cancel.clone(),
            deadline,
        ));
        Listening {
            port,
            cancel,
            waiter,
        }
    }

    async fn send(port: u16, raw: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn get(port: u16, target: &str, host: Option<&str>) -> String {
        let host = host.map_or_else(|| format!("127.0.0.1:{port}"), str::to_owned);
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n")
    }

    #[tokio::test]
    async fn invalid_callbacks_are_answered_and_never_consume_or_cancel_the_attempt() {
        let l = listen(IssMode::Absent, Duration::from_secs(30)).await;
        let good = format!("/callback/unit?code=c0de&state={STATE}");
        let bad: Vec<String> = vec![
            get(
                l.port,
                &format!("/callback/other?code=c&state={STATE}"),
                None,
            ),
            get(
                l.port,
                &format!("/callback/unit/?code=c&state={STATE}"),
                None,
            ),
            get(l.port, "/callback/unit?code=c&state=wrong", None),
            get(l.port, "/callback/unit?code=c", None),
            get(
                l.port,
                &format!("/callback/unit?code=c&state={STATE}&state={STATE}"),
                None,
            ),
            get(
                l.port,
                &format!("/callback/unit?code=c&code=d&state={STATE}"),
                None,
            ),
            get(
                l.port,
                &format!("/callback/unit?code=c&state={STATE}&extra=1"),
                None,
            ),
            get(l.port, &good, Some("localhost")),
            get(l.port, &good, Some("127.0.0.1:1")),
            format!("POST {good} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", l.port),
            format!("GET {good} HTTP/1.1\r\n\r\n"),
            format!(
                "GET {good} HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nHost: 127.0.0.1:{p}\r\n\r\n",
                p = l.port
            ),
            format!(
                "GET /{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                "a".repeat(8000),
                l.port
            ),
        ];
        for request in &bad {
            let reply = send(l.port, request).await;
            assert!(
                reply.is_empty() || reply.starts_with("HTTP/1.1 400"),
                "{request:?} -> {reply:?}"
            );
            assert!(!reply.contains("Sign-in received"), "{request:?}");
        }
        assert!(
            !l.waiter.is_finished(),
            "invalid input must not end the attempt"
        );
        let reply = send(l.port, &get(l.port, &good, None)).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        match l.waiter.await.unwrap() {
            Ok(Callback::Code(code)) => assert_eq!(code, "c0de"),
            other => panic!("{:?}", other.err()),
        }
        // The listener is gone: a late or replayed callback cannot complete anything.
        // The listener moved into the finished waiter, so it is dropped; probing the
        // port would race another test that was handed the same ephemeral port.
    }

    #[tokio::test]
    async fn a_second_valid_callback_cannot_replace_the_first() {
        let l = listen(IssMode::Absent, Duration::from_secs(30)).await;
        let first = get(
            l.port,
            &format!("/callback/unit?code=first&state={STATE}"),
            None,
        );
        let second = get(
            l.port,
            &format!("/callback/unit?code=second&state={STATE}"),
            None,
        );
        let (a, b) = tokio::join!(send(l.port, &first), send(l.port, &second));
        assert_eq!(
            [&a, &b]
                .iter()
                .filter(|r| r.starts_with("HTTP/1.1 200"))
                .count(),
            1,
            "{a:?} {b:?}"
        );
        assert!(matches!(l.waiter.await.unwrap(), Ok(Callback::Code(_))));
    }

    #[tokio::test]
    async fn issuer_response_mode_is_enforced_on_a_matched_attempt() {
        for (mode, query, expect_mismatch) in [
            (IssMode::Advertised, "code=c&state=S", true),
            (
                IssMode::Advertised,
                "code=c&state=S&iss=https%3A%2F%2F127.0.0.1%3A1%2Fevil",
                true,
            ),
            (IssMode::Advertised, "error=access_denied&state=S", true),
            (
                IssMode::Absent,
                "code=c&state=S&iss=https%3A%2F%2F127.0.0.1%3A9002%2Fas",
                true,
            ),
            (
                IssMode::Advertised,
                "code=c&state=S&iss=https%3A%2F%2F127.0.0.1%3A9002%2Fas",
                false,
            ),
        ] {
            let l = listen(mode, Duration::from_secs(30)).await;
            let query = query.replace("state=S", &format!("state={STATE}"));
            let _ = send(
                l.port,
                &get(l.port, &format!("/callback/unit?{query}"), None),
            )
            .await;
            let result = l.waiter.await.unwrap();
            if expect_mismatch {
                assert!(matches!(result, Ok(Callback::Mismatch)), "{mode:?} {query}");
            } else {
                assert!(matches!(result, Ok(Callback::Code(_))), "{mode:?} {query}");
            }
        }
        let l = listen(IssMode::Absent, Duration::from_secs(30)).await;
        let _ = send(
            l.port,
            &get(
                l.port,
                &format!("/callback/unit?error=access_denied&state={STATE}"),
                None,
            ),
        )
        .await;
        assert!(matches!(l.waiter.await.unwrap(), Ok(Callback::Denied)));
    }

    #[tokio::test]
    async fn connection_ceiling_and_slow_headers_do_not_consume_the_attempt() {
        let l = listen(IssMode::Absent, Duration::from_secs(30)).await;
        // Fill every slot with a connection that never finishes its headers.
        let mut idle = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            idle.push(TcpStream::connect(("127.0.0.1", l.port)).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The next socket is closed at once, with no handler or buffer reserved.
        let mut extra = TcpStream::connect(("127.0.0.1", l.port)).await.unwrap();
        let mut byte = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_millis(800), extra.read(&mut byte)).await;
        assert!(matches!(closed, Ok(Ok(0)) | Ok(Err(_))), "{closed:?}");
        assert!(!l.waiter.is_finished());
        // Slow headers expire independently of the overall deadline, freeing slots.
        tokio::time::sleep(HEADER_DEADLINE + Duration::from_millis(500)).await;
        let reply = send(
            l.port,
            &get(
                l.port,
                &format!("/callback/unit?code=ok&state={STATE}"),
                None,
            ),
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(matches!(l.waiter.await.unwrap(), Ok(Callback::Code(_))));
        drop(idle);
    }

    #[tokio::test]
    async fn cancellation_and_the_deadline_close_the_listener() {
        let l = listen(IssMode::Absent, Duration::from_secs(30)).await;
        l.cancel.cancel();
        assert!(matches!(l.waiter.await.unwrap(), Err(Refusal::Cancelled)));
        let l = listen(IssMode::Absent, Duration::from_millis(150)).await;
        assert!(matches!(l.waiter.await.unwrap(), Err(Refusal::Timeout)));
        // The listener moved into the finished waiter, so it is dropped; probing the
        // port would race another test that was handed the same ephemeral port.
    }

    #[test]
    fn pkce_state_and_verifier_are_fresh_and_long_enough() {
        let a = random_token();
        let b = random_token();
        assert_ne!(a, b);
        assert!(
            a.len() >= 43
                && a.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
    }
}
