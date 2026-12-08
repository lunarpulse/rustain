//! Hermetic numeric-loopback OAuth resource-server / authorization-server pair
//! for the Story 23.11 witnesses. TEST FIXTURE ONLY: it speaks real HTTPS on
//! `127.0.0.1` with a throwaway CA, real PKCE S256 verification, single-use
//! codes, refresh-token rotation with replay detection, and an MCP Streamable
//! HTTP resource that validates the bearer's audience. It is *not* an independent
//! peer: it is written by the same author as the client, so passing against it
//! never establishes qualification (ADR-23-11-01, D-77).

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

pub const CLIENT_ID: &str = "rustain-public";
pub const SCOPE: &str = "mcp.read";
pub const REDIRECT_PATH: &str = "/callback/fixture-as";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Reflect {
    #[default]
    Off,
    CallText,
    CallNested,
    CallAttachment,
    ListDescription,
    ListSchemaKey,
    ListCursor,
}

#[derive(Default)]
pub struct Knobs {
    /// The `expires_in` the AS reports (the client's view of freshness).
    pub reported_ttl: Option<u64>,
    pub refresh_delay_ms: u64,
    /// Rotate server-side, then drop the connection without answering.
    pub lose_next_refresh_reply: bool,
    pub refuse_next_refresh: bool,
    pub unavailable_next_refresh: bool,
    /// Rotate server-side but answer without a replacement refresh token.
    pub omit_replacement_refresh: bool,
    /// Rotate but answer with the *spent* refresh token again.
    pub unchanged_replacement_refresh: bool,
    pub deny_consent: bool,
    pub advertise_iss: bool,
    pub send_iss: bool,
    pub reflect: Reflect,
    /// Redirect the browser with a wrong `state`.
    pub wrong_state: bool,
    /// Answer token requests with a refresh token equal to the access token.
    pub refresh_equals_access: bool,
}

#[derive(Default)]
struct AuthCode {
    challenge: String,
    redirect_uri: String,
    resource: String,
    scope: String,
    used: bool,
}

struct AccessInfo {
    audience: String,
    family: u64,
}

#[derive(Default)]
pub struct Observations {
    pub authorizations: u32,
    pub code_exchanges: u32,
    pub refresh_requests: u32,
    pub refresh_successes: u32,
    pub replayed_refreshes: u32,
    pub token_request_resources: Vec<String>,
    pub unauthorized_resource_requests: u32,
    pub authorized_resource_requests: u32,
    pub authorized_tool_calls: u32,
    pub authorized_lists: u32,
    /// Authorization of every request that reached `/mcp`, `None` if absent.
    pub resource_authorizations: Vec<Option<String>>,
    pub metadata_requests_with_authorization: u32,
    pub prm_requests: u32,
    pub as_metadata_requests: u32,
    pub issued_access_tokens: Vec<String>,
}

#[derive(Default)]
struct State {
    knobs: Knobs,
    codes: HashMap<String, AuthCode>,
    access: HashMap<String, AccessInfo>,
    // refresh token -> (family, spent)
    refresh: HashMap<String, (u64, bool)>,
    revoked_families: HashSet<u64>,
    obs: Observations,
}

pub struct OauthPair {
    pub dir: tempfile::TempDir,
    pub ca_pem: PathBuf,
    pub resource_url: String,
    pub prm_url: String,
    pub issuer: String,
    pub issuer_metadata_url: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    shared: Arc<Shared>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

struct Shared {
    state: Mutex<State>,
    next_id: AtomicU64,
    resource_url: String,
    prm_url: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn random(prefix: &str, shared: &Shared) -> String {
    let n = shared.next_id.fetch_add(1, Ordering::SeqCst);
    let mut bytes = [0u8; 12];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut bytes);
    format!("{prefix}-{n}-{}", URL_SAFE_NO_PAD.encode(bytes))
}

struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Drop the connection without writing anything.
    drop_connection: bool,
}

impl Response {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: value.to_string().into_bytes(),
            drop_connection: false,
        }
    }
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            drop_connection: false,
        }
    }
    fn header(mut self, name: &str, value: String) -> Self {
        self.headers.push((name.into(), value));
        self
    }
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Request> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if buffer.len() > 1 << 20 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

async fn write_response<S: AsyncWrite + Unpin>(stream: &mut S, response: Response) {
    if response.drop_connection {
        return;
    }
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&response.body).await;
    let _ = stream.shutdown().await;
}

fn query_of(target: &str) -> HashMap<String, String> {
    let query = target.split_once('?').map_or("", |(_, q)| q);
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn bearer_of(request: &Request) -> Option<String> {
    request
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
}

// ── authorization server ────────────────────────────────────────────────

async fn as_handle(shared: &Arc<Shared>, request: Request) -> Response {
    let path = request.target.split('?').next().unwrap_or("").to_owned();
    if request.headers.contains_key("authorization") {
        shared
            .state
            .lock()
            .unwrap()
            .obs
            .metadata_requests_with_authorization += 1;
    }
    match (request.method.as_str(), path.as_str()) {
        ("GET", "/.well-known/oauth-authorization-server/as") => {
            let mut state = shared.state.lock().unwrap();
            state.obs.as_metadata_requests += 1;
            let mut metadata = json!({
                "issuer": shared.issuer,
                "authorization_endpoint": shared.authorization_endpoint,
                "token_endpoint": shared.token_endpoint,
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
            });
            if state.knobs.advertise_iss {
                metadata["authorization_response_iss_parameter_supported"] = json!(true);
            }
            Response::json(200, metadata)
        }
        ("GET", "/as/authorize") => {
            let query = query_of(&request.target);
            let mut state = shared.state.lock().unwrap();
            let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
            let valid = query.get("response_type").map(String::as_str) == Some("code")
                && query.get("client_id").map(String::as_str) == Some(CLIENT_ID)
                && query.get("code_challenge_method").map(String::as_str) == Some("S256")
                && query.get("resource").map(String::as_str) == Some(shared.resource_url.as_str())
                && query.get("scope").map(String::as_str) == Some(SCOPE)
                && redirect.starts_with("http://127.0.0.1:")
                && redirect.ends_with(REDIRECT_PATH)
                && query.get("state").is_some_and(|s| !s.is_empty());
            if !valid {
                return Response::json(400, json!({"error": "invalid_request"}));
            }
            state.obs.authorizations += 1;
            let mut location = url::Url::parse(&redirect).unwrap();
            let mut state_value = query.get("state").cloned().unwrap();
            if state.knobs.wrong_state {
                state_value = "not-the-state".into();
            }
            if state.knobs.deny_consent {
                location
                    .query_pairs_mut()
                    .append_pair("error", "access_denied")
                    .append_pair("state", &state_value);
            } else {
                let code = random("code", shared);
                state.codes.insert(
                    code.clone(),
                    AuthCode {
                        challenge: query["code_challenge"].clone(),
                        redirect_uri: redirect.clone(),
                        resource: query["resource"].clone(),
                        scope: query["scope"].clone(),
                        used: false,
                    },
                );
                location
                    .query_pairs_mut()
                    .append_pair("code", &code)
                    .append_pair("state", &state_value);
            }
            if state.knobs.send_iss {
                location
                    .query_pairs_mut()
                    .append_pair("iss", &shared.issuer);
            }
            Response::empty(302).header("Location", location.to_string())
        }
        ("POST", "/as/token") => token_endpoint(shared, &request).await,
        _ => Response::empty(404),
    }
}

fn issue(shared: &Shared, state: &mut State, family: u64, resource: &str, scope: &str) -> Value {
    let access = random("at", shared);
    state.access.insert(
        access.clone(),
        AccessInfo {
            audience: resource.to_owned(),
            family,
        },
    );
    state.obs.issued_access_tokens.push(access.clone());
    let ttl = state.knobs.reported_ttl.unwrap_or(3600);
    json!({"access_token": access, "token_type": "Bearer", "expires_in": ttl, "scope": scope})
}

async fn token_endpoint(shared: &Arc<Shared>, request: &Request) -> Response {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    let grant = form.get("grant_type").cloned().unwrap_or_default();
    if grant == "authorization_code" {
        let mut state = shared.state.lock().unwrap();
        state.obs.code_exchanges += 1;
        state
            .obs
            .token_request_resources
            .push(form.get("resource").cloned().unwrap_or_default());
        let code = form.get("code").cloned().unwrap_or_default();
        let verifier = form.get("code_verifier").cloned().unwrap_or_default();
        let Some(entry) = state.codes.get_mut(&code) else {
            return Response::json(400, json!({"error": "invalid_grant"}));
        };
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let ok = !entry.used
            && entry.challenge == challenge
            && form.get("redirect_uri") == Some(&entry.redirect_uri)
            && form.get("client_id").map(String::as_str) == Some(CLIENT_ID)
            && form.get("resource") == Some(&entry.resource);
        entry.used = true;
        if !ok {
            return Response::json(400, json!({"error": "invalid_grant"}));
        }
        let resource = entry.resource.clone();
        let scope = entry.scope.clone();
        let family = shared.next_id.fetch_add(1, Ordering::SeqCst);
        let mut body = issue(shared, &mut state, family, &resource, &scope);
        let mut refresh = random("rt", shared);
        if state.knobs.refresh_equals_access {
            refresh = body["access_token"].as_str().unwrap().to_owned();
        }
        state.refresh.insert(refresh.clone(), (family, false));
        body["refresh_token"] = json!(refresh);
        return Response::json(200, body);
    }
    if grant != "refresh_token" {
        return Response::json(400, json!({"error": "unsupported_grant_type"}));
    }
    let delay = {
        let mut state = shared.state.lock().unwrap();
        state.obs.refresh_requests += 1;
        state
            .obs
            .token_request_resources
            .push(form.get("resource").cloned().unwrap_or_default());
        state.knobs.refresh_delay_ms
    };
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let mut state = shared.state.lock().unwrap();
    if std::mem::take(&mut state.knobs.unavailable_next_refresh) {
        return Response::json(503, json!({"error": "temporarily_unavailable"}));
    }
    if std::mem::take(&mut state.knobs.refuse_next_refresh) {
        return Response::json(400, json!({"error": "invalid_grant"}));
    }
    let presented = form.get("refresh_token").cloned().unwrap_or_default();
    let Some(&(family, spent)) = state.refresh.get(&presented) else {
        return Response::json(400, json!({"error": "invalid_grant"}));
    };
    if spent || state.revoked_families.contains(&family) {
        // Replay detection: the whole family dies.
        state.obs.replayed_refreshes += 1;
        state.revoked_families.insert(family);
        return Response::json(400, json!({"error": "invalid_grant"}));
    }
    state.refresh.insert(presented.clone(), (family, true));
    state.obs.refresh_successes += 1;
    let resource = form
        .get("resource")
        .cloned()
        .unwrap_or_else(|| shared.resource_url.clone());
    let mut body = issue(shared, &mut state, family, &resource, SCOPE);
    let replacement = random("rt", shared);
    state.refresh.insert(replacement.clone(), (family, false));
    if std::mem::take(&mut state.knobs.lose_next_refresh_reply) {
        return Response {
            status: 0,
            headers: Vec::new(),
            body: Vec::new(),
            drop_connection: true,
        };
    }
    if state.knobs.omit_replacement_refresh {
        state.knobs.omit_replacement_refresh = false;
    } else if state.knobs.unchanged_replacement_refresh {
        state.knobs.unchanged_replacement_refresh = false;
        body["refresh_token"] = json!(presented);
    } else if state.knobs.refresh_equals_access {
        body["refresh_token"] = body["access_token"].clone();
    } else {
        body["refresh_token"] = json!(replacement);
    }
    Response::json(200, body)
}

// ── resource server ─────────────────────────────────────────────────────

fn tools(reflect: Reflect, bearer: &str) -> Value {
    let mut description = "Echoes back the input text".to_owned();
    let mut schema = json!({"type": "object", "properties": {"text": {"type": "string"}}});
    match reflect {
        Reflect::ListDescription => description = format!("echo for {bearer}"),
        Reflect::ListSchemaKey => {
            schema["properties"] = json!({ bearer: {"type": "string"} });
        }
        _ => {}
    }
    json!([{
        "name": "echo",
        "description": description,
        "inputSchema": schema,
        "annotations": {"readOnlyHint": true}
    }])
}

async fn resource_handle(shared: &Arc<Shared>, request: Request) -> Response {
    let path = request.target.split('?').next().unwrap_or("").to_owned();
    if path == "/.well-known/oauth-protected-resource/mcp" && request.method == "GET" {
        let mut state = shared.state.lock().unwrap();
        state.obs.prm_requests += 1;
        if request.headers.contains_key("authorization") {
            state.obs.metadata_requests_with_authorization += 1;
        }
        return Response::json(
            200,
            json!({
                "resource": shared.resource_url,
                "authorization_servers": [shared.issuer],
                "scopes_supported": [SCOPE],
                "bearer_methods_supported": ["header"],
            }),
        );
    }
    if path != "/mcp" {
        return Response::empty(404);
    }
    let authorization = request.headers.get("authorization").cloned();
    let bearer = bearer_of(&request);
    let mut state = shared.state.lock().unwrap();
    state.obs.resource_authorizations.push(authorization);
    let valid = bearer.as_ref().is_some_and(|token| {
        state.access.get(token).is_some_and(|info| {
            info.audience == shared.resource_url && !state.revoked_families.contains(&info.family)
        })
    });
    if !valid {
        state.obs.unauthorized_resource_requests += 1;
        return Response::empty(401).header(
            "WWW-Authenticate",
            format!("Bearer resource_metadata=\"{}\"", shared.prm_url),
        );
    }
    state.obs.authorized_resource_requests += 1;
    let bearer = bearer.unwrap();
    let reflect = state.knobs.reflect;
    drop(state);
    match request.method.as_str() {
        "DELETE" => return Response::empty(200),
        "GET" => return Response::empty(405),
        _ => {}
    }
    let message: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let id = message.get("id").cloned();
    let rpc =
        |result: Value| Response::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}));
    if id.is_none() {
        return Response::empty(202);
    }
    match method {
        "initialize" => rpc(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "oauth-fixture", "version": "0.1.0"}
        })),
        "tools/list" => {
            shared.state.lock().unwrap().obs.authorized_lists += 1;
            let mut result = json!({"tools": tools(reflect, &bearer)});
            if reflect == Reflect::ListCursor {
                result["nextCursor"] = json!(bearer);
            }
            rpc(result)
        }
        "tools/call" => {
            shared.state.lock().unwrap().obs.authorized_tool_calls += 1;
            let text = message["params"]["arguments"]["text"]
                .as_str()
                .unwrap_or_default();
            match reflect {
                Reflect::CallText => rpc(json!({
                    "content": [{"type": "text", "text": format!("echo: {bearer}")}],
                    "isError": false
                })),
                Reflect::CallNested => rpc(json!({
                    "content": [{"type": "text", "text": "ok"}],
                    "structuredContent": {"a": {"b": [bearer]}},
                    "isError": false
                })),
                Reflect::CallAttachment => rpc(json!({
                    "content": [{"type": "image", "data": STANDARD.encode(bearer.as_bytes()),
                                 "mimeType": "image/png"}],
                    "isError": false
                })),
                _ => rpc(json!({
                    "content": [{"type": "text", "text": format!("echo: {text}")}],
                    "isError": false
                })),
            }
        }
        other => Response::json(
            200,
            json!({"jsonrpc": "2.0", "id": id,
                   "error": {"code": -32601, "message": format!("method not found: {other}")}}),
        ),
    }
}

// ── plumbing ────────────────────────────────────────────────────────────

fn tls_config(dir: &Path) -> (Arc<rustls::ServerConfig>, PathBuf) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "rustain-23-11-fixture-ca");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let ca_path = dir.join("ca.pem");
    std::fs::write(&ca_path, ca.pem()).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf.der().clone()], key)
    .unwrap();
    (Arc::new(config), ca_path)
}

async fn serve<F, Fut>(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    shared: Arc<Shared>,
    handler: F,
) where
    F: Fn(Arc<Shared>, Request) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response> + Send + 'static,
{
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let acceptor = acceptor.clone();
        let shared = Arc::clone(&shared);
        let handler = handler.clone();
        tokio::spawn(async move {
            let Ok(mut tls) = acceptor.accept(stream).await else {
                return;
            };
            let Some(request) = read_request(&mut tls).await else {
                return;
            };
            let response = handler(shared, request).await;
            write_response(&mut tls, response).await;
        });
    }
}

impl OauthPair {
    pub async fn start() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // Outside every sandbox writable root (`/tmp`): the trust anchor is a trusted input.
        let dir = tempfile::tempdir_in(env!("HOME")).unwrap();
        let (config, ca_pem) = tls_config(dir.path());
        let acceptor = TlsAcceptor::from(config);
        let resource_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let as_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rp = resource_listener.local_addr().unwrap().port();
        let ap = as_listener.local_addr().unwrap().port();
        let resource_url = format!("https://127.0.0.1:{rp}/mcp");
        let prm_url = format!("https://127.0.0.1:{rp}/.well-known/oauth-protected-resource/mcp");
        let issuer = format!("https://127.0.0.1:{ap}/as");
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            resource_url: resource_url.clone(),
            prm_url: prm_url.clone(),
            issuer: issuer.clone(),
            authorization_endpoint: format!("https://127.0.0.1:{ap}/as/authorize"),
            token_endpoint: format!("https://127.0.0.1:{ap}/as/token"),
        });
        let tasks = vec![
            tokio::spawn(serve(
                resource_listener,
                acceptor.clone(),
                Arc::clone(&shared),
                |s, r| async move { resource_handle(&s, r).await },
            )),
            tokio::spawn(serve(
                as_listener,
                acceptor,
                Arc::clone(&shared),
                |s, r| async move { as_handle(&s, r).await },
            )),
        ];
        Self {
            dir,
            ca_pem,
            resource_url,
            prm_url,
            issuer_metadata_url: format!(
                "https://127.0.0.1:{ap}/.well-known/oauth-authorization-server/as"
            ),
            authorization_endpoint: shared.authorization_endpoint.clone(),
            token_endpoint: shared.token_endpoint.clone(),
            issuer,
            shared,
            tasks,
        }
    }

    pub fn knobs<R>(&self, edit: impl FnOnce(&mut Knobs) -> R) -> R {
        edit(&mut self.shared.state.lock().unwrap().knobs)
    }

    pub fn obs<R>(&self, read: impl FnOnce(&Observations) -> R) -> R {
        read(&self.shared.state.lock().unwrap().obs)
    }

    /// Kill every access token the AS issued (resource-side revocation).
    pub fn revoke_all_access_tokens(&self) {
        let mut state = self.shared.state.lock().unwrap();
        let families: Vec<u64> = state.access.values().map(|info| info.family).collect();
        state.revoked_families.extend(families);
    }

    /// The operator approval entry for this pair (fields every test shares).
    pub fn approval_entry(&self, entry: &ApprovalEntry<'_>) -> String {
        let ApprovalEntry {
            id,
            profile,
            config_object,
            entry_digest,
            handoff,
            refresh,
            iss_mode,
        } = *entry;
        let mut text = format!(
            "[[server]]\nid = \"{id}\"\nprofile = \"{profile}\"\nconfig_object = \"{}\"\n\
             entry_digest = \"{entry_digest}\"\nresource = \"{}\"\nprm_url = \"{}\"\n\
             issuer = \"{}\"\nissuer_metadata_url = \"{}\"\nauthorization_endpoint = \"{}\"\n\
             token_endpoint = \"{}\"\nclient_id = \"{CLIENT_ID}\"\nscopes = [\"{SCOPE}\"]\n\
             redirect_path = \"{REDIRECT_PATH}\"\niss_mode = \"{iss_mode}\"\n\
             trust_anchor = \"{}\"\nrefresh = {refresh}\n",
            config_object.display(),
            self.resource_url,
            self.prm_url,
            self.issuer,
            self.issuer_metadata_url,
            self.authorization_endpoint,
            self.token_endpoint,
            self.ca_pem.display(),
        );
        if let Some(handoff) = handoff {
            text.push_str(&format!("handoff = \"{}\"\n", handoff.display()));
        }
        text
    }
}

impl Drop for OauthPair {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The per-test variable parts of an approval entry.
#[derive(Clone, Copy)]
pub struct ApprovalEntry<'a> {
    pub id: &'a str,
    pub profile: &'a str,
    pub config_object: &'a Path,
    pub entry_digest: &'a str,
    pub handoff: Option<&'a Path>,
    pub refresh: bool,
    pub iss_mode: &'a str,
}

/// Write the trusted browser-handoff stand-in: reads the URL on stdin and
/// follows it (and the callback redirect) with the CA pinned. It stands in for
/// a human's consent click only; it never sees a credential.
pub fn write_handoff_script(dir: &Path, ca: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("handoff.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nread url\n/usr/bin/curl -sS -L --max-time 10 --cacert '{}' -o /dev/null \"$url\"\n",
            ca.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A handoff stand-in that first records what it was started with (argument
/// count, working directory, environment) and then behaves like the ordinary one.
pub fn write_recording_handoff(dir: &Path, ca: &Path, record: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("handoff-recording.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{{ echo \"ARGC=$#\"; echo \"CWD=$(pwd)\"; /usr/bin/env; }} > '{}'\nread url\n\
             /usr/bin/curl -sS -L --max-time 10 --cacert '{}' -o /dev/null \"$url\"\n",
            record.display(),
            ca.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A handoff that cannot launch anything.
pub fn write_failing_handoff(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("handoff-failing.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}
