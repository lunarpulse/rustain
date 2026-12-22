//! A scripted ACP *agent* process for the 24.5 client witnesses.
//!
//! This is a test fixture built on the same SDK as the client under test, so it is evidence
//! of the client's behaviour against a real process over real stdio, NOT independent interop
//! evidence (risk R245-5). Behaviour is selected by argv (the operator's registration fixes
//! it; the environment is empty): `echo`, `hold <fence-dir>`, `stop <reason>`, `version <n>`,
//! `oversize`, `flood <n>`, `exit-after-update`, `ignore-cancel`, `probe <paths...>`,
//! `script <op>...` and the internal `sleeper` / `probe-child` roles it re-executes itself as.
//!
//! `script` ops (each result is streamed back as one text chunk `opN=<result>`):
//! `read:<path>[:<line>:<limit>]`, `write:<path>:<text>`, `perm:<kind>:<path-or-cmd>`,
//! `term:<command>`, `termout`, `termwait`, `termkill`, `termrelease`,
//! `termout-of:<file>`, `termkill-of:<file>` (a terminal id another spoke published),
//! `say:<text>`, `fence:<dir>` (wait for `<dir>/release`), `save-term:<file>`,
//! `pid` (report own pid), `descendant` (start a sleeping child, report its pid),
//! `hang` (never finish).

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use agent_client_protocol::{self as acp, Client as _};
use futures::task::LocalSpawnExt as _;
use tokio::sync::{mpsc, oneshot};

struct Peer {
    args: Vec<String>,
    updates: mpsc::UnboundedSender<(acp::SessionNotification, oneshot::Sender<()>)>,
    conn: RefCell<Option<Rc<acp::AgentSideConnection>>>,
    terminal: RefCell<Option<acp::TerminalId>>,
    cancelled: Cell<bool>,
    cwd: RefCell<PathBuf>,
}

/// Descriptors above stderr this process still holds (a leaked host handle shows up here).
fn open_descriptors() -> Vec<i32> {
    (3..256)
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0)
        .collect()
}

impl Peer {
    fn conn(&self) -> Rc<acp::AgentSideConnection> {
        self.conn.borrow().clone().expect("connection set")
    }

    async fn say(&self, session: &acp::SessionId, text: &str) {
        let (tx, rx) = oneshot::channel();
        let note = acp::SessionNotification::new(
            session.clone(),
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text.to_owned().into())),
        );
        if self.updates.send((note, tx)).is_ok() {
            let _ = rx.await;
        }
    }

    async fn wait_for_file(path: &Path) {
        while !path.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    }

    async fn script(&self, session: &acp::SessionId, ops: &[String]) {
        for (index, op) in ops.iter().enumerate() {
            // `@cwd` is the spoke's brokered workspace, which only the peer's own session knows.
            let op = op.replace("@cwd", &self.cwd.borrow().display().to_string());
            let mut parts = op.splitn(4, ':');
            let verb = parts.next().unwrap_or("");
            let a = parts.next().unwrap_or("").to_owned();
            let b = parts.next().unwrap_or("").to_owned();
            let c = parts.next().unwrap_or("").to_owned();
            let result: String = match verb {
                "say" => {
                    self.say(
                        session,
                        &format!("{a}{}{b}", if b.is_empty() { "" } else { ":" }),
                    )
                    .await;
                    continue;
                }
                "fence" => {
                    Self::wait_for_file(&PathBuf::from(&a).join("release")).await;
                    "released".to_owned()
                }
                "read" | "readx" | "readlen" => {
                    // `readx` presents another session's id: a callback for a session this
                    // attempt does not own.
                    let id = if verb == "readx" {
                        acp::SessionId::new("another-session")
                    } else {
                        session.clone()
                    };
                    let mut req = acp::ReadTextFileRequest::new(id, PathBuf::from(&a));
                    req.line = b.parse().ok();
                    req.limit = c.parse().ok();
                    match self.conn().read_text_file(req).await {
                        Ok(r) if verb == "readlen" => format!("ok:len={}", r.content.len()),
                        Ok(r) => format!("ok:[{}]", r.content),
                        Err(e) => format!("err:{}", e.code),
                    }
                }
                "write" => {
                    let req = acp::WriteTextFileRequest::new(session.clone(), PathBuf::from(&a), b);
                    match self.conn().write_text_file(req).await {
                        Ok(_) => "ok".to_owned(),
                        Err(e) => format!("err:{}", e.code),
                    }
                }
                "perm" => {
                    let kind = match a.as_str() {
                        "read" => acp::ToolKind::Read,
                        "edit" => acp::ToolKind::Edit,
                        "execute" => acp::ToolKind::Execute,
                        "fetch" => acp::ToolKind::Fetch,
                        _ => acp::ToolKind::Other,
                    };
                    let mut fields = acp::ToolCallUpdateFields::new()
                        .kind(kind)
                        .title(format!("{kind:?}"));
                    if kind == acp::ToolKind::Execute {
                        fields = fields.raw_input(serde_json::json!({ "command": b }));
                    } else if !b.is_empty() {
                        fields =
                            fields.locations(vec![acp::ToolCallLocation::new(PathBuf::from(&b))]);
                    }
                    let request = acp::RequestPermissionRequest::new(
                        session.clone(),
                        acp::ToolCallUpdate::new(format!("call-{index}"), fields),
                        vec![
                            acp::PermissionOption::new(
                                "allow-always",
                                "Always",
                                acp::PermissionOptionKind::AllowAlways,
                            ),
                            acp::PermissionOption::new(
                                "allow",
                                "Allow once",
                                acp::PermissionOptionKind::AllowOnce,
                            ),
                            acp::PermissionOption::new(
                                "reject",
                                "Reject once",
                                acp::PermissionOptionKind::RejectOnce,
                            ),
                        ],
                    );
                    match self.conn().request_permission(request).await {
                        Ok(r) => match r.outcome {
                            acp::RequestPermissionOutcome::Cancelled => "cancelled".to_owned(),
                            acp::RequestPermissionOutcome::Selected(s) => {
                                format!("selected:{}", s.option_id.0)
                            }
                            _ => "other".to_owned(),
                        },
                        Err(e) => format!("err:{}", e.code),
                    }
                }
                "term" => {
                    let mut req = acp::CreateTerminalRequest::new(session.clone(), "sh");
                    req.args = vec![
                        "-c".into(),
                        format!(
                            "{a}{}{b}{}{c}",
                            if b.is_empty() { "" } else { ":" },
                            if c.is_empty() { "" } else { ":" }
                        ),
                    ];
                    req.output_byte_limit = Some(64);
                    match self.conn().create_terminal(req).await {
                        Ok(r) => {
                            *self.terminal.borrow_mut() = Some(r.terminal_id.clone());
                            format!("ok:{}", r.terminal_id.0)
                        }
                        Err(e) => format!("err:{}", e.code),
                    }
                }
                "save-term" => {
                    if let Some(id) = self.terminal.borrow().as_ref() {
                        let _ = std::fs::write(&a, id.0.as_bytes());
                    }
                    "saved".to_owned()
                }
                "termout" | "termwait" | "termkill" | "termrelease" | "termout-of"
                | "termkill-of" => {
                    let id = if verb.ends_with("-of") {
                        std::fs::read_to_string(&a)
                            .ok()
                            .map(|s| acp::TerminalId::new(s.trim().to_owned()))
                    } else {
                        self.terminal.borrow().clone()
                    };
                    let Some(id) = id else {
                        self.say(session, &format!("op{index}=no-terminal\u{1e}"))
                            .await;
                        continue;
                    };
                    match verb {
                        "termout" | "termout-of" => match self
                            .conn()
                            .terminal_output(acp::TerminalOutputRequest::new(session.clone(), id))
                            .await
                        {
                            Ok(r) => format!(
                                "ok:[{}]truncated={},exit={:?}",
                                r.output,
                                r.truncated,
                                r.exit_status.map(|s| s.exit_code)
                            ),
                            Err(e) => format!("err:{}", e.code),
                        },
                        "termwait" => match self
                            .conn()
                            .wait_for_terminal_exit(acp::WaitForTerminalExitRequest::new(
                                session.clone(),
                                id,
                            ))
                            .await
                        {
                            Ok(r) => format!(
                                "ok:exit={:?}/{:?}",
                                r.exit_status.exit_code, r.exit_status.signal
                            ),
                            Err(e) => format!("err:{}", e.code),
                        },
                        "termkill" | "termkill-of" => match self
                            .conn()
                            .kill_terminal(acp::KillTerminalRequest::new(session.clone(), id))
                            .await
                        {
                            Ok(_) => "ok".to_owned(),
                            Err(e) => format!("err:{}", e.code),
                        },
                        _ => match self
                            .conn()
                            .release_terminal(acp::ReleaseTerminalRequest::new(session.clone(), id))
                            .await
                        {
                            Ok(_) => "ok".to_owned(),
                            Err(e) => format!("err:{}", e.code),
                        },
                    }
                }
                "pid" => format!("{}", std::process::id()),
                "pwd" => self.cwd.borrow().display().to_string(),
                "descendant" => {
                    let child = std::process::Command::new(std::env::current_exe().unwrap())
                        .arg("sleeper")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .spawn();
                    match child {
                        Ok(child) => format!("pid={}", child.id()),
                        Err(e) => format!("spawn-failed:{:?}", e.raw_os_error()),
                    }
                }
                "hang" => {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                other => format!("unknown-op:{other}"),
            };
            self.say(session, &format!("op{index}={result}\u{1e}"))
                .await;
        }
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Agent for Peer {
    async fn initialize(
        &self,
        _: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error> {
        let version = match self.args.first().map(String::as_str) {
            Some("version") => self
                .args
                .get(1)
                .and_then(|n| n.parse::<u16>().ok())
                .unwrap_or(0),
            _ => 1,
        };
        let version = serde_json::from_value::<acp::ProtocolVersion>(serde_json::json!(version))
            .unwrap_or(acp::ProtocolVersion::V0);
        Ok(
            acp::InitializeResponse::new(version).agent_info(acp::Implementation::new(
                "rustain-acp-fixture-peer",
                "0.0.0",
            )),
        )
    }

    async fn authenticate(
        &self,
        _: acp::AuthenticateRequest,
    ) -> Result<acp::AuthenticateResponse, acp::Error> {
        Ok(acp::AuthenticateResponse::default())
    }

    async fn new_session(
        &self,
        args: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        *self.cwd.borrow_mut() = args.cwd;
        Ok(acp::NewSessionResponse::new("fixture-session"))
    }

    async fn load_session(
        &self,
        _: acp::LoadSessionRequest,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        Ok(acp::LoadSessionResponse::new())
    }

    async fn prompt(&self, args: acp::PromptRequest) -> Result<acp::PromptResponse, acp::Error> {
        let session = args.session_id.clone();
        let prompt_text: String = args
            .prompt
            .iter()
            .filter_map(|b| match b {
                acp::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect();
        let mode = self.args.first().cloned().unwrap_or_default();
        match mode.as_str() {
            "hold" => {
                self.say(&session, "first-update").await;
                Self::wait_for_file(&PathBuf::from(&self.args[1]).join("release")).await;
                self.say(&session, "final-reply").await;
            }
            "stop" => {
                self.say(&session, "partial-update").await;
                let reason = match self.args.get(1).map(String::as_str) {
                    Some("refusal") => acp::StopReason::Refusal,
                    Some("max_tokens") => acp::StopReason::MaxTokens,
                    Some("max_turn_requests") => acp::StopReason::MaxTurnRequests,
                    Some("cancelled") => acp::StopReason::Cancelled,
                    _ => acp::StopReason::EndTurn,
                };
                return Ok(acp::PromptResponse::new(reason));
            }
            "oversize" => {
                self.say(&session, "before-oversize").await;
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(&vec![b'a'; 1_048_577]);
                let _ = out.flush();
                drop(out);
                std::future::pending::<()>().await;
            }
            "flood" => {
                let n: usize = self.args.get(1).and_then(|s| s.parse().ok()).unwrap_or(17);
                let location = self.cwd.borrow().join("seed.txt");
                // One write: the host reads every frame in the same pass, with no reply possible
                // between them, so the count of unanswered requests is exact.
                let mut burst = Vec::new();
                for id in 0..n {
                    let frame = serde_json::json!({
                        "jsonrpc": "2.0", "id": 9000 + id, "method": "session/request_permission",
                        "params": {
                            "sessionId": session.0.as_ref(),
                            "toolCall": { "toolCallId": format!("flood-{id}"), "kind": "edit", "title": "x",
                                          "locations": [{"path": location}] },
                            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
                        }
                    });
                    burst.extend_from_slice(frame.to_string().as_bytes());
                    burst.push(b'\n');
                }
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(&burst);
                let _ = out.flush();
                drop(out);
                std::future::pending::<()>().await;
            }
            "exit-after-update" => {
                self.say(&session, "last-words").await;
                std::process::exit(3);
            }
            "ignore-cancel" => {
                self.say(&session, "started").await;
                loop {
                    sleep(Duration::from_secs(3600)).await;
                }
            }
            "probe" => {
                let mut report = String::new();
                let mut vars: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
                vars.sort();
                report.push_str(&format!("env={vars:?};"));
                let marker = std::fs::write("scratch-probe", b"x").is_ok();
                report.push_str(&format!("scratch_write={marker};"));
                let mut paths: Vec<String> = self.args[1..].to_vec();
                // The spoke's own brokered workspace, which only the broker may reach.
                let cwd = self.cwd.borrow().clone();
                paths.push(cwd.join("seed.txt").display().to_string());
                for path in &paths {
                    let read = std::fs::read(path).map(|_| "readable").unwrap_or("denied");
                    let write = std::fs::OpenOptions::new()
                        .append(true)
                        .open(path)
                        .map(|_| "writable")
                        .unwrap_or("denied");
                    report.push_str(&format!("{path}:{read}/{write};"));
                }
                let created = std::fs::write(cwd.join("direct-write.txt"), b"x").is_ok();
                report.push_str(&format!("workspace_create={created};"));
                let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
                report.push_str(&format!(
                    "socket={};",
                    if socket >= 0 { "open" } else { "denied" }
                ));
                let unix = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
                report.push_str(&format!(
                    "unix={};",
                    if unix >= 0 { "open" } else { "denied" }
                ));
                report.push_str(&format!("fds={:?}", open_descriptors()));
                // Descendant: the same checks, from a child that inherits the confinement.
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("probe-child")
                    .args(&paths)
                    .stdin(std::process::Stdio::null())
                    .output();
                match child {
                    Ok(out) => report.push_str(&format!(
                        ";child[{}]",
                        String::from_utf8_lossy(&out.stdout).trim()
                    )),
                    Err(_) => report.push_str(";child[spawn-failed]"),
                }
                self.say(&session, &format!("PROBE {report}")).await;
            }
            "script" => {
                let ops = self.args[1..].to_vec();
                self.script(&session, &ops).await;
            }
            // `echo` and anything else.
            _ => {
                self.say(&session, &format!("echo:{prompt_text}")).await;
            }
        }
        if self.cancelled.get() {
            return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
        }
        Ok(acp::PromptResponse::new(acp::StopReason::EndTurn))
    }

    async fn cancel(&self, _: acp::CancelNotification) -> Result<(), acp::Error> {
        self.cancelled.set(true);
        Ok(())
    }

    async fn set_session_mode(
        &self,
        _: acp::SetSessionModeRequest,
    ) -> Result<acp::SetSessionModeResponse, acp::Error> {
        Ok(acp::SetSessionModeResponse::default())
    }

    async fn ext_method(&self, _: acp::ExtRequest) -> Result<acp::ExtResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn ext_notification(&self, _: acp::ExtNotification) -> Result<(), acp::Error> {
        Ok(())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("sleeper") => {
            std::thread::sleep(Duration::from_secs(3600));
            return;
        }
        Some("probe-child") => {
            let mut report = String::new();
            report.push_str(&format!(
                "scratch_write={};",
                std::fs::write("scratch-child", b"x").is_ok()
            ));
            for path in &args[1..] {
                let read = std::fs::read(path).map(|_| "readable").unwrap_or("denied");
                report.push_str(&format!("{path}:{read};"));
            }
            let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            report.push_str(&format!(
                "socket={};",
                if socket >= 0 { "open" } else { "denied" }
            ));
            let mut vars: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
            vars.sort();
            report.push_str(&format!("env={vars:?};fds={:?}", open_descriptors()));
            println!("{report}");
            return;
        }
        _ => {}
    }
    // The strict sandbox profile denies every socket call (`socketpair` included), and a tokio
    // I/O runtime creates one at start-up, so this peer runs on a plain local executor with
    // blocking std pipes on helper threads.
    let mut pool = futures::executor::LocalPool::new();
    let spawner = pool.spawner();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let peer = Rc::new(Peer {
        args,
        updates: tx,
        conn: RefCell::new(None),
        terminal: RefCell::new(None),
        cancelled: Cell::new(false),
        cwd: RefCell::new(PathBuf::new()),
    });
    let (conn, io) =
        acp::AgentSideConnection::new(peer.clone(), StdoutWriter, StdinReader::start(), {
            let spawner = spawner.clone();
            move |fut| {
                let _ = spawner.spawn_local(fut);
            }
        });
    let conn = Rc::new(conn);
    // The peer calls the client back through the same connection.
    *peer.conn.borrow_mut() = Some(conn.clone());
    let notify_conn = conn.clone();
    let _ = spawner.spawn_local(async move {
        while let Some((note, ack)) = rx.recv().await {
            let _ = notify_conn.session_notification(note).await;
            let _ = ack.send(());
        }
    });
    let _ = pool.run_until(io);
}

/// `tokio::time::sleep` without a time driver: a helper thread wakes the task.
async fn sleep(duration: Duration) {
    let (tx, rx) = oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// Frames from the host, read by a helper thread (a blocking `read` on fd 0).
struct StdinReader {
    chunks: futures::channel::mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Vec<u8>,
    at: usize,
}

impl StdinReader {
    fn start() -> Self {
        let (tx, chunks) = futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut stdin = std::io::stdin().lock();
            let mut buffer = vec![0u8; 8192];
            loop {
                match stdin.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.unbounded_send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            chunks,
            pending: Vec::new(),
            at: 0,
        }
    }
}

impl futures::io::AsyncRead for StdinReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        out: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use futures::StreamExt as _;
        loop {
            if self.at < self.pending.len() {
                let n = out.len().min(self.pending.len() - self.at);
                out[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
                self.at += n;
                return std::task::Poll::Ready(Ok(n));
            }
            match self.chunks.poll_next_unpin(cx) {
                std::task::Poll::Ready(Some(chunk)) => {
                    self.pending = chunk;
                    self.at = 0;
                }
                std::task::Poll::Ready(None) => return std::task::Poll::Ready(Ok(0)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
    }
}

/// Frames to the host: a blocking write on fd 1 (the host always reads).
struct StdoutWriter;

impl futures::io::AsyncWrite for StdoutWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let mut out = std::io::stdout().lock();
        std::task::Poll::Ready(
            out.write_all(buf)
                .and_then(|()| out.flush())
                .map(|()| buf.len()),
        )
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(std::io::stdout().flush())
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}
