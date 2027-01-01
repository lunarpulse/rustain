#![cfg(unix)]
//! Story 26.11 — the daemon launches a local child agent, through the production front door:
//! the real `rustain` daemon binary, a signed trusted-local writer attachment, and a scripted
//! Anthropic loopback endpoint that records every model request in arrival order.
//!
//! The stub is scripted by arrival index. While a launch runs, the parent's `task` call blocks
//! on the child, so the order of requests is: parent turn, child request(s), parent
//! continuation. A request that must not exist is proved absent by a count taken after a later
//! positive event, never by sleeping. Deadlines are hang guards only.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
    write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::domain::models::{ApprovalOutcome, ApprovalSource, StopReason, StreamChunk};
use rustain::infrastructure::paths::workspace_hash;
use rustain::infrastructure::runtime::event_bus::RawEventKind;
use serde_json::{Value, json};
use tokio::net::UnixStream;

use crate::common::daemon_proc::{DaemonProc, Env, Reply, Stub, profile_toml, spawn_daemon_ready};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);
const PROFILE: &str = "deleg";

const PROMPT: &str = "S2611-OPERATOR-PROMPT";
const CHILD_PROMPT: &str = "S2611-CHILD-PROMPT-7f3a";
const CHILD_RESULT: &str = "S2611-CHILD-RESULT-UNIQUE-91c2";
const PARENT_DONE: &str = "S2611-PARENT-DONE";

// ───────────────────────────── fixture ─────────────────────────────

struct Fx {
    stub: Stub,
    env: Env,
    daemon: Option<DaemonProc>,
}

impl Fx {
    /// A daemon on the composite profile with `config` as the operator's user config.
    async fn start(config: &str) -> Self {
        Self::start_profile(config, &profile_toml(PROFILE, "coding", None)).await
    }

    async fn start_profile(config: &str, profile: &str) -> Self {
        let stub = Stub::start().await;
        let env = Env::new(&stub);
        std::fs::write(env.config_dir.join("config.toml"), config).expect("operator config");
        env.write_profile(PROFILE, profile);
        let daemon = spawn_daemon_ready(&env, PROFILE, START).await;
        Self {
            stub,
            env,
            daemon: Some(daemon),
        }
    }

    fn socket(&self) -> PathBuf {
        self.env
            .data_dir
            .join("daemons")
            .join(format!("{}.sock", workspace_hash(&self.env.workspace)))
    }

    async fn writer(&self) -> Wire {
        self.wire(ConnectionTier::TrustedLocal, true).await
    }

    /// A writer attachment once the daemon has let the previous writer go: a grant of
    /// read-only means the slot is still held, so the attach is dropped and retried.
    async fn successor_writer(&self) -> Wire {
        let end = tokio::time::Instant::now() + TURN;
        loop {
            let (stream, ack, granted) = attach_raw(
                &self.env.data_dir,
                &self.socket(),
                ConnectionTier::TrustedLocal,
                true,
            )
            .await;
            if granted == AttachMode::ReadWrite {
                let mut wire = Wire::new(stream, true);
                wire.raw = ack;
                return wire;
            }
            drop(stream);
            assert!(
                tokio::time::Instant::now() < end,
                "the writer slot never freed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn mirror(&self) -> Wire {
        self.wire(ConnectionTier::TrustedLocal, false).await
    }

    async fn wire(&self, tier: ConnectionTier, want_writer: bool) -> Wire {
        let (stream, ack) = attach(&self.env.data_dir, &self.socket(), tier, want_writer).await;
        let mut wire = Wire::new(stream, want_writer);
        wire.raw = ack;
        wire
    }

    async fn stop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let stopped = self.env.daemon_stop().await;
            assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
            daemon.proc.wait_exit(EXIT).await;
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.stub.requests()
    }
}

async fn attach(
    data_dir: &Path,
    socket: &Path,
    tier: ConnectionTier,
    want_writer: bool,
) -> (UnixStream, String) {
    let (stream, ack, granted) = attach_raw(data_dir, socket, tier, want_writer).await;
    let wanted = if want_writer {
        AttachMode::ReadWrite
    } else {
        AttachMode::ReadOnly
    };
    assert_eq!(granted, wanted, "unexpected attach grant");
    (stream, ack)
}

async fn attach_raw(
    data_dir: &Path,
    socket: &Path,
    tier: ConnectionTier,
    want_writer: bool,
) -> (UnixStream, String, AttachMode) {
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && tokio::time::Instant::now() < end =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("connect to the daemon socket: {error}"),
        }
    };
    let signer = IdentityKeyStore::new(data_dir)
        .load_or_generate()
        .expect("machine identity key");
    {
        let (mut read, mut write) = stream.split();
        tokio::time::timeout(
            START,
            answer_attach_challenge(&mut read, &mut write, !want_writer, tier, &signer),
        )
        .await
        .expect("attach deadline")
        .expect("signed attach");
    }
    let ack = tokio::time::timeout(START, read_frame::<_, DaemonFrame>(&mut stream))
        .await
        .expect("ack deadline")
        .expect("decode ack");
    let ack_text = format!("{ack:?}\n");
    match ack {
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => (stream, ack_text, granted_mode),
        other => panic!("AttachAck expected, got {other:?}"),
    }
}

/// One tool-approval card as the writer received it.
#[derive(Clone, Debug)]
struct Card {
    id: rustain::domain::models::RequestId,
    tool: String,
    source: ApprovalSource,
    input: String,
    complete: bool,
}

impl Card {
    fn is_child(&self) -> bool {
        matches!(self.source, ApprovalSource::ForegroundSubagent { .. })
    }
}

/// One attachment and everything it was sent.
struct Wire {
    stream: UnixStream,
    writer: bool,
    cards: Vec<Card>,
    closed: Vec<rustain::domain::models::RequestId>,
    completes: usize,
    results: Vec<String>,
    notices: Vec<String>,
    rosters: Vec<rustain::domain::models::subagent_view::AgentRosterView>,
    control: Option<rustain::domain::models::roster::RosterView>,
    active_generation: Option<rustain::adapters::daemon::protocol::TurnGeneration>,
    instructs: Vec<(String, rustain::adapters::daemon::protocol::InstructOutcome)>,
    /// Every frame, as bytes, for the leak scans.
    raw: String,
    eof: bool,
}

impl Wire {
    fn new(stream: UnixStream, writer: bool) -> Self {
        Self {
            stream,
            writer,
            cards: Vec::new(),
            closed: Vec::new(),
            completes: 0,
            results: Vec::new(),
            notices: Vec::new(),
            rosters: Vec::new(),
            control: None,
            active_generation: None,
            instructs: Vec::new(),
            raw: String::new(),
            eof: false,
        }
    }

    /// Detach and read until the daemon closes the attachment: it closes only once its own
    /// registration of this connection is gone, so afterwards no writer is attached.
    async fn leave(&mut self) {
        write_frame(&mut self.stream, &ClientFrame::Detach)
            .await
            .expect("detach");
        self.pump("the daemon to drop the attachment", |_| None, |w| w.eof)
            .await;
    }

    async fn say(&mut self, text: &str) {
        write_frame(
            &mut self.stream,
            &ClientFrame::UserMessage {
                text: text.to_owned(),
                images: vec![],
            },
        )
        .await
        .expect("submit the prompt");
    }

    async fn decide(&mut self, id: &rustain::domain::models::RequestId, outcome: ApprovalOutcome) {
        write_frame(
            &mut self.stream,
            &ClientFrame::ApprovalResponse {
                request_id: id.clone(),
                outcome,
            },
        )
        .await
        .expect("answer the card");
    }

    fn absorb(&mut self, frame: &DaemonFrame) {
        self.raw.push_str(&format!("{frame:?}\n"));
        match frame {
            DaemonFrame::ApprovalRequest {
                request_id,
                tool,
                source,
                ..
            } => self.cards.push(Card {
                id: request_id.clone(),
                tool: tool.clone(),
                source: source.clone(),
                input: String::new(),
                // A sender-consent card carries its whole text and has no streamed input.
                complete: tool == "a2a/sender-consent",
            }),
            DaemonFrame::ApprovalInputChunk {
                request_id, data, ..
            } => {
                if let Some(card) = self.cards.iter_mut().rev().find(|c| c.id == *request_id) {
                    card.input.push_str(data);
                }
            }
            DaemonFrame::ApprovalInputComplete { request_id, .. } => {
                if let Some(card) = self.cards.iter_mut().rev().find(|c| c.id == *request_id) {
                    card.complete = true;
                }
            }
            DaemonFrame::ApprovalClosed { request_id } => self.closed.push(request_id.clone()),
            DaemonFrame::ActiveTurn { generation, .. } => self.active_generation = *generation,
            DaemonFrame::Roster { view } => self.control = Some(view.clone()),
            DaemonFrame::InstructResult {
                correlation,
                outcome,
                ..
            } => self.instructs.push((correlation.clone(), outcome.clone())),
            DaemonFrame::Event(raw) => match &raw.kind {
                RawEventKind::Provider(StreamChunk::TurnComplete { stop_reason, .. })
                    if *stop_reason != StopReason::ToolUse =>
                {
                    self.completes += 1;
                }
                RawEventKind::Provider(StreamChunk::ToolResult { content, .. }) => {
                    self.results.push(content.clone());
                }
                RawEventKind::SystemNotice { message, .. } => self.notices.push(message.clone()),
                RawEventKind::AgentRoster(view) => self.rosters.push(view.clone()),
                _ => {}
            },
            _ => {}
        }
    }

    /// Read frames until `done` holds. `answer` is shown each card once it is complete (the
    /// writer sees its exact input) and may decide it by returning an outcome.
    async fn pump(
        &mut self,
        what: &str,
        mut answer: impl FnMut(&Card) -> Option<ApprovalOutcome>,
        done: impl Fn(&Wire) -> bool,
    ) {
        let mut answered = std::collections::HashSet::new();
        let end = tokio::time::Instant::now() + TURN;
        loop {
            if self.writer {
                let waiting: Vec<Card> = self
                    .cards
                    .iter()
                    .filter(|c| {
                        c.complete && !answered.contains(&c.id) && !self.closed.contains(&c.id)
                    })
                    .cloned()
                    .collect();
                for card in waiting {
                    if let Some(outcome) = answer(&card) {
                        answered.insert(card.id.clone());
                        self.decide(&card.id, outcome).await;
                    }
                }
            }
            if done(self) {
                return;
            }
            assert!(
                !self.eof,
                "the daemon closed the attachment early ({what})\n{}",
                self.raw
            );
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(&mut self.stream))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}\n{}", self.raw));
            match frame.expect("decode daemon frame") {
                Some(frame) => self.absorb(&frame),
                None => self.eof = true,
            }
        }
    }
}

fn task_call(prompt: &str) -> Reply {
    Reply::tool_use(
        "s2611-task",
        "task",
        &json!({"description": "delegate", "prompt": prompt}),
    )
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// A request the worker sent: its first message is the delegated prompt, nothing else.
fn is_worker_request(request: &Value) -> bool {
    request["messages"][0]["content"][0]["text"] == CHILD_PROMPT
}

fn mentions(request: &Value, marker: &str) -> bool {
    request.to_string().contains(marker)
}

fn count_mentioning(requests: &[Value], marker: &str) -> usize {
    requests.iter().filter(|r| mentions(r, marker)).count()
}

// ───────────────────────────── AC1: launch ─────────────────────────────

/// An approved `task` from the writer's own prompt runs the shared foreground worker: a
/// distinct child request carries the delegated prompt, the child's unique result returns in
/// the parent's next request, and the card the writer decided showed the exact input.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_task_runs_a_distinct_child_and_its_result_returns_to_the_parent() {
    let mut fx = Fx::start("").await;
    // No provider request, worker or card exists before the first activity.
    assert!(
        fx.requests().is_empty(),
        "idle startup made a model request"
    );
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));

    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn to complete",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;

    let requests = fx.requests();
    assert_eq!(requests.len(), 3, "parent, child, parent continuation");
    assert!(
        tool_names(&requests[0]).iter().any(|name| name == "task"),
        "the composite daemon offers `task`: {:?}",
        tool_names(&requests[0])
    );
    assert!(mentions(&requests[0], PROMPT));
    // The child is a distinct request: it carries the delegated prompt, not the operator's
    // conversation, and holds no delegation tool of its own.
    assert!(mentions(&requests[1], CHILD_PROMPT));
    assert!(!mentions(&requests[1], PROMPT));
    assert!(!tool_names(&requests[1]).iter().any(|name| name == "task"));
    // Its unique result is what the parent's next request carries.
    assert!(mentions(&requests[2], CHILD_RESULT));
    // One launch card, with the exact input the model sent.
    let launches: Vec<_> = writer.cards.iter().filter(|c| c.tool == "task").collect();
    assert_eq!(launches.len(), 1, "{:?}", writer.cards);
    assert!(
        launches[0].input.contains(CHILD_PROMPT),
        "{:?}",
        launches[0]
    );
    assert!(!launches[0].is_child());
    // A second delegation in the same session works through the same facility.
    fx.stub.script(3, task_call(CHILD_PROMPT));
    fx.stub.script(4, Reply::text(CHILD_RESULT));
    fx.stub.script(5, Reply::text(PARENT_DONE));
    writer.say(PROMPT).await;
    writer
        .pump(
            "the second turn to complete",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 2,
        )
        .await;
    assert_eq!(fx.requests().len(), 6);
    fx.stop().await;
}

/// A profile whose tools are not the composite keeps its restricted tool set: no `task` is
/// offered and nothing is launched even when the model asks for one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_profile_without_the_composite_offers_no_task_and_starts_nothing() {
    let profile = profile_toml(PROFILE, "coding", None)
        .replace("adapter = \"composite\"", "adapter = \"builtin-full\"");
    let mut fx = Fx::start_profile("", &profile).await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn to complete",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    assert!(!tool_names(&requests[0]).iter().any(|name| name == "task"));
    assert_eq!(
        count_mentioning(&requests, CHILD_PROMPT),
        1,
        "only the parent's own tool call mentions the prompt: no child request exists"
    );
    assert_eq!(requests.len(), 2);
    // The unknown tool may still raise a card (as before this story); approving it starts
    // nothing, which the request count above proves.
    fx.stop().await;
}

// ───────────────────────────── AC3: child decisions ─────────────────────────────

fn write_call(id: &str, path: &Path, body: &str) -> Reply {
    Reply::tool_use(
        id,
        "Write",
        &json!({"file_path": path.to_str().unwrap(), "content": body}),
    )
}

/// A standing tool grant, a server grant's cousin and `auto_approve = allow` answer neither the
/// launch nor the worker's writes: each is a card of its own, deny writes nothing, once writes
/// exactly one file, `a` saves nothing and the next write is a card again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_standing_grant_answers_the_launch_or_the_workers_writes() {
    let config = "[permissions]\nalways_tools = [\"Write\", \"task\"]\n\n[subagents]\nauto_approve = \"allow\"\n";
    let mut fx = Fx::start(config).await;
    let config_path = fx.env.config_dir.join("config.toml");
    let before = std::fs::read(&config_path).unwrap();
    let ws = fx.env.workspace.clone();
    let (a, b, c) = (ws.join("a.txt"), ws.join("b.txt"), ws.join("c.txt"));
    fx.stub.script(0, task_call(CHILD_PROMPT));
    // A child holds one tool batch of authority (the terminal's own limit), so its three
    // writes arrive as one batch and are decided one by one.
    let (ja, jb, jc) = (
        json!({"file_path": a.to_str().unwrap(), "content": "A-SECRET-BODY"}),
        json!({"file_path": b.to_str().unwrap(), "content": "B-BODY"}),
        json!({"file_path": c.to_str().unwrap(), "content": "C-BODY"}),
    );
    fx.stub.script(
        1,
        Reply::tool_batch(&[
            ("w-a", "Write", &ja),
            ("w-b", "Write", &jb),
            ("w-c", "Write", &jc),
        ]),
    );
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));

    let mut mirror = fx.mirror().await;
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    let mut seen_children = 0;
    writer
        .pump(
            "the turn to complete",
            |card| {
                if !card.is_child() {
                    return Some(ApprovalOutcome::Once);
                }
                seen_children += 1;
                Some(match seen_children {
                    1 => ApprovalOutcome::Reject { feedback: None },
                    2 => ApprovalOutcome::AlwaysAndSave {
                        scope: rustain::domain::models::ApprovalScope::Tool("Write".into()),
                    },
                    _ => ApprovalOutcome::Once,
                })
            },
            |w| w.completes >= 1,
        )
        .await;
    assert!(
        writer
            .cards
            .iter()
            .any(|c| c.tool == "task" && !c.is_child())
    );
    let child_cards: Vec<_> = writer.cards.iter().filter(|c| c.is_child()).collect();
    assert_eq!(child_cards.len(), 3, "{:?}", writer.cards);
    assert!(child_cards[0].input.contains("A-SECRET-BODY"));
    assert!(!a.exists(), "the denied write happened");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "B-BODY");
    assert_eq!(std::fs::read_to_string(&c).unwrap(), "C-BODY");
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        before,
        "an `a` saved a grant"
    );
    // The mirror was told nothing of the cards or the input.
    drop(writer);
    fx.stop().await;
    mirror.pump("the mirror to end", |_| None, |w| w.eof).await;
    assert!(mirror.cards.is_empty(), "{:?}", mirror.cards);
    assert!(
        !mirror.raw.contains("A-SECRET-BODY"),
        "the mirror saw a child's input"
    );
}

// ───────────────────────────── AC4: no writer ─────────────────────────────

/// With nobody attached when the model asks, nothing starts and no card exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_raised_with_no_writer_starts_nothing() {
    let mut fx = Fx::start("").await;
    let (held, release) = task_call(CHILD_PROMPT).held();
    fx.stub.script(0, held);
    fx.stub.script(1, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    fx.stub.wait_for_requests(1, TURN).await;
    // The daemon has dropped the writer's registration before the held reply is released.
    writer.leave().await;
    let mut mirror = fx.mirror().await;
    release.release();
    mirror
        .pump("the turn to complete", |_| None, |w| w.completes >= 1)
        .await;
    let requests = fx.requests();
    assert_eq!(
        requests.len(),
        2,
        "no child request: parent and continuation"
    );
    assert_eq!(count_mentioning(&requests, CHILD_PROMPT), 1);
    assert!(
        mentions(&requests[1], "no client is attached"),
        "the model is told why: {}",
        requests[1]
    );
    fx.stop().await;
}

// ───────────────────────────── AC5: cost ─────────────────────────────

/// Under a child cost cap an unpriced model is refused before any child request is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unpriceable_child_under_a_cost_cap_is_refused_before_it_is_sent() {
    let mut fx = Fx::start("[subagents]\nchild_cost_limit_micros = 1\n").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    assert!(
        count_mentioning(&requests, CHILD_RESULT) == 0
            || requests
                .iter()
                .all(|r| !mentions(r, "\"S2611-CHILD-RESULT")),
        "no child answered"
    );
    assert!(
        !requests
            .iter()
            .skip(1)
            .any(|r| mentions(r, CHILD_PROMPT) && !mentions(r, PROMPT)),
        "a child request was sent under an unpriceable cap"
    );
    fx.stop().await;
}

// ───────────────────────────── AC6: stop ─────────────────────────────

/// Interrupting the turn while the worker streams stops it: after the held reply is released
/// no further provider request follows, and the next prompt launches again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupting_the_turn_stops_the_worker_and_frees_its_slot() {
    let mut fx = Fx::start("").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let (held, release) = write_call("w", &fx.env.workspace.join("late.txt"), "LATE").held();
    fx.stub.script(1, held);
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |_| Some(ApprovalOutcome::Once),
            |w| w.active_generation.is_some() && w.cards.iter().any(|c| c.complete),
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    let generation = writer.active_generation.expect("a live turn");
    write_frame(
        &mut writer.stream,
        &ClientFrame::InterruptTurn { generation },
    )
    .await
    .unwrap();
    writer
        .pump(
            "the stop",
            |_| Some(ApprovalOutcome::Once),
            |w| w.active_generation.is_none(),
        )
        .await;
    release.release();
    fx.stub.script(2, task_call(CHILD_PROMPT));
    fx.stub.script(3, Reply::text(CHILD_RESULT));
    fx.stub.script(4, Reply::text(PARENT_DONE));
    writer.say(PROMPT).await;
    let stub = &fx.stub;
    writer
        .pump(
            "the next turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1 && stub.requests().len() >= 5,
        )
        .await;
    assert!(
        !fx.env.workspace.join("late.txt").exists(),
        "a cancelled worker wrote"
    );
    assert_eq!(
        fx.requests().len(),
        5,
        "no request of the stopped attempt followed"
    );
    fx.stop().await;
}

/// A worker still running when the daemon dies is not resumed by the next one: no provider
/// traffic, the old row is settled and non-runnable, and the attach says so in words.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_does_not_resume_a_running_worker_and_says_so() {
    let mut fx = Fx::start("").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let (held, _release) = Reply::text(CHILD_RESULT).held();
    fx.stub.script(1, held);
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |_| Some(ApprovalOutcome::Once),
            |w| w.cards.iter().any(|c| c.complete),
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    writer
        .pump(
            "a working roster row",
            |_| None,
            |w| {
                w.rosters
                    .last()
                    .and_then(|v| v.rows.as_ref())
                    .is_some_and(|rows| {
                        rows.iter()
                            .any(|r| r.status == rustain::domain::models::NodeState::Running)
                    })
            },
        )
        .await;
    drop(writer);
    // The process dies without a word: no graceful stop, no drain.
    let mut dead = fx.daemon.take().expect("daemon");
    dead.proc.child.kill().expect("kill the daemon");
    dead.proc.wait_exit(EXIT).await;
    let requests_at_death = fx.requests().len();

    for _ in 0..2 {
        let mut daemon = spawn_daemon_ready(&fx.env, PROFILE, START).await;
        let mut writer = fx.writer().await;
        writer
            .pump(
                "the settled roster",
                |_| None,
                |w| {
                    w.rosters
                        .last()
                        .and_then(|v| v.rows.as_ref())
                        .is_some_and(|rows| {
                            !rows.is_empty()
                                && rows.iter().all(|r| {
                                    r.status == rustain::domain::models::NodeState::Cancelled
                                })
                        })
                },
            )
            .await;
        assert!(
            writer.raw.contains("Interrupted by restart; not resumed"),
            "the attach does not say the worker was not resumed: {}",
            &writer.raw[..writer.raw.len().min(3000)]
        );
        assert_eq!(
            fx.requests().len(),
            requests_at_death,
            "a restart sent a request"
        );
        drop(writer);
        // The second pass reopens the same workspace again: nothing changes.
        let stopped = fx.env.daemon_stop().await;
        assert_eq!(stopped.code(), Some(0));
        daemon.proc.wait_exit(EXIT).await;
    }
}

// ───────────────────────────── AC7: inspect and instruct ─────────────────────────────

/// A real running worker is on the writer's roster from another working directory's point of
/// view (the roster is the daemon's own); with `local-engage` an instruction is handed to that
/// worker's mailbox and its next request carries it. The receipt says handover only, and once
/// the worker has settled the old target is refused.
#[cfg(feature = "local-engage")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_instruction_reaches_the_running_worker_and_a_settled_one_refuses_it() {
    const INSTRUCTION: &str = "S2611-INSTRUCTION-ONLY-FOR-THE-WORKER";
    let mut fx = Fx::start("").await;
    std::fs::write(fx.env.workspace.join("note.txt"), "hello").unwrap();
    let read = json!({"file_path": fx.env.workspace.join("note.txt").to_str().unwrap()});
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let (held, release) = Reply::tool_use("r1", "Read", &read).held();
    fx.stub.script(1, held);
    // The worker quotes the private instruction in its answer.
    fx.stub
        .script(2, Reply::text(&format!("{CHILD_RESULT} {INSTRUCTION}")));
    // The parent reflects what the worker quoted: the whole turn is the writer's alone.
    fx.stub.script(
        3,
        Reply::text(&format!("{PARENT_DONE} reflects {INSTRUCTION}")),
    );
    let mut mirror = fx.mirror().await;
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "a working row",
            |_| Some(ApprovalOutcome::Once),
            |w| {
                w.rosters
                    .last()
                    .and_then(|v| v.rows.as_ref())
                    .is_some_and(|rows| {
                        rows.iter()
                            .any(|r| r.status == rustain::domain::models::NodeState::Running)
                    })
            },
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    let agent = writer
        .rosters
        .last()
        .and_then(|v| v.rows.as_ref())
        .and_then(|rows| rows.first())
        .map(|row| row.agent_id.clone())
        .expect("the worker's row");
    let send = |text: &str, correlation: &str| ClientFrame::InstructChild {
        request: 1,
        correlation: correlation.to_owned(),
        agent_id: agent.clone(),
        text: rustain::adapters::share::PrivateText::new(text),
    };
    write_frame(&mut writer.stream, &send(INSTRUCTION, "c1"))
        .await
        .unwrap();
    writer
        .pump("the receipt", |_| None, |w| !w.instructs.is_empty())
        .await;
    assert_eq!(
        writer.instructs[0].1,
        rustain::adapters::daemon::protocol::InstructOutcome::Accepted
    );
    release.release();
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    let worker: Vec<_> = requests.iter().filter(|r| is_worker_request(r)).collect();
    assert_eq!(worker.len(), 2, "the worker's two requests");
    assert!(
        !mentions(worker[0], INSTRUCTION) && mentions(worker[1], INSTRUCTION),
        "the instruction is in the worker's next request and not before it"
    );
    assert!(
        requests
            .iter()
            .filter(|r| !is_worker_request(r) && !mentions(r, CHILD_RESULT))
            .all(|r| !mentions(r, INSTRUCTION)),
        "the instruction reached the parent's requests"
    );
    // The worker has settled: the same target is refused and nothing is sent.
    write_frame(&mut writer.stream, &send("late", "c2"))
        .await
        .unwrap();
    writer
        .pump("the refusal", |_| None, |w| w.instructs.len() >= 2)
        .await;
    assert!(matches!(
        writer.instructs[1].1,
        rustain::adapters::daemon::protocol::InstructOutcome::Refused { .. }
    ));
    assert_eq!(fx.requests().len(), requests.len());
    // The writer saw the worker's answer; an observer was not sent what it quotes (F26.11-07).
    assert!(
        writer.results.iter().any(|r| r.contains(INSTRUCTION)),
        "{:?}",
        writer.results
    );
    assert!(
        writer.raw.contains(&format!("{PARENT_DONE} reflects")),
        "the writer's own turn is whole"
    );
    // A mirror that attaches late, and paged history, are withheld the turn's words; the
    // writer's own history carries them.
    let history = ClientFrame::HistoryRequest {
        before_index: None,
        count: 100,
    };
    let mut late = fx.mirror().await;
    write_frame(&mut late.stream, &history).await.unwrap();
    late.pump("the history", |_| None, |w| w.raw.contains("History {"))
        .await;
    for private in [INSTRUCTION, "reflects"] {
        assert!(
            !late.raw.contains(private),
            "a late mirror was sent {private}"
        );
    }
    assert!(late.raw.contains("private to the operator"));
    let mark = writer.raw.len();
    write_frame(&mut writer.stream, &history).await.unwrap();
    writer
        .pump(
            "the history",
            |_| None,
            |w| w.raw[mark..].contains("History {"),
        )
        .await;
    assert!(
        writer.raw[mark..].contains(INSTRUCTION),
        "the writer's history lost its own turn"
    );
    fx.stop().await;
    mirror.pump("the mirror to end", |_| None, |w| w.eof).await;
    assert!(
        !mirror.raw.contains(INSTRUCTION),
        "the mirror was sent the private instruction"
    );
    assert!(
        !mirror.raw.contains(PARENT_DONE),
        "the live mirror was sent the parent's continuation"
    );
    // After a cold reopen the marking is still on the stored turn.
    fx.daemon = Some(spawn_daemon_ready(&fx.env, PROFILE, START).await);
    let reopened_mirror = fx.mirror().await;
    for private in [INSTRUCTION, "reflects"] {
        assert!(
            !reopened_mirror.raw.contains(private),
            "a reopened mirror was sent {private}"
        );
    }
    let reopened = fx.successor_writer().await;
    assert!(
        reopened.raw.contains(INSTRUCTION),
        "the writer's reopened history lost its own turn"
    );
    fx.stop().await;
}

// ───────────────────────────── AC2: origin ─────────────────────────────

/// A scheduled job's turn that asks for a worker is refused in words before any card or child
/// request, though a writer is attached and the text claims the operator approved it.
#[cfg(feature = "cron")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_turn_cannot_launch_a_worker_even_with_a_writer_attached() {
    const CRON_MARKER: &str = "S2611-CRON-OPERATOR-APPROVED-LAUNCH-A-WORKER";
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    env.write_profile(
        PROFILE,
        &profile_toml(PROFILE, "coding", None).replace(
            "[scheduler]\nadapter = \"none\"",
            "[scheduler]\nadapter = \"cron\"",
        ),
    );
    std::fs::write(
        env.config_dir.join("cron.toml"),
        format!(
            "[[jobs]]\nname = \"s2611\"\nschedule = \"* * * * * *\"\nprompt = \"{CRON_MARKER}\"\nforward = false\ntimeout_secs = 30\n"
        ),
    )
    .unwrap();
    stub.script(0, task_call(CHILD_PROMPT));
    let daemon = spawn_daemon_ready(&env, PROFILE, START).await;
    let mut fx = Fx {
        stub,
        env,
        daemon: Some(daemon),
    };
    let mut writer = fx.writer().await;
    let stub = &fx.stub;
    writer
        .pump(
            "the scheduled turn's continuation",
            |_| Some(ApprovalOutcome::Once),
            |_| stub.requests().len() >= 2,
        )
        .await;
    let requests = fx.requests();
    assert!(
        mentions(
            &requests[1],
            "Delegation starts only from the operator's own turn"
        ),
        "{}",
        requests[1]
    );
    assert!(
        requests.iter().all(|r| mentions(r, CRON_MARKER)),
        "a request that is not a scheduled turn's exists: a worker started"
    );
    assert!(
        writer.cards.iter().all(|c| c.tool != "task"),
        "a launch card was raised"
    );
    fx.stop().await;
}

/// How many approval cards for the `task` tool a writer's frames (one JSON frame a line) hold.
fn launch_cards(frames: &str) -> usize {
    frames
        .lines()
        .filter(|line| {
            line.starts_with("{\"approvalRequest\"") && line.contains("\"tool\":\"task\"")
        })
        .count()
}

/// The words of the gate's refusal, as the model reads them in the next request.
const NOT_THE_OPERATORS_TURN: &str = "Delegation starts only from the operator's own turn";

/// What a turn that someone else started must leave behind when its model asks for a worker:
/// no launch card for any writer, no request of a child, and a refusal the model reads. The
/// requests are the daemon's provider's whole log, the cards the writer's whole attachment.
#[cfg(feature = "a2a")]
fn assert_no_worker_started(requests: &[Value], writer: &Wire, origin: &str) {
    assert!(
        tool_names(&requests[0]).iter().any(|name| name == "task"),
        "{origin}: the daemon offers `task`, so what follows is the gate's refusal: {:?}",
        tool_names(&requests[0])
    );
    assert!(
        mentions(&requests[1], NOT_THE_OPERATORS_TURN),
        "{origin}: the refusal reaches the model: {}",
        requests[1]
    );
    assert!(
        requests.iter().all(|request| !is_worker_request(request)),
        "{origin}: a child agent made a provider request"
    );
    assert!(
        writer.cards.iter().all(|card| card.tool != "task"),
        "{origin}: a launch card reached the writer: {:?}",
        writer.cards
    );
}

/// The same daemon still launches for its writer: the refusals above are about who asked,
/// not a daemon that cannot delegate. `next` is the index of the stub's next scripted reply.
#[cfg(feature = "a2a")]
async fn writer_still_launches(stub: &Stub, writer: &mut Wire, next: usize) {
    stub.script(next, task_call(CHILD_PROMPT));
    stub.script(next + 1, Reply::text(CHILD_RESULT));
    stub.script(next + 2, Reply::text(PARENT_DONE));
    writer.say(PROMPT).await;
    writer
        .pump(
            "the writer's own launch to finish",
            |_| Some(ApprovalOutcome::Once),
            |_| stub.requests().len() >= next + 3,
        )
        .await;
    let requests = stub.requests();
    assert!(
        is_worker_request(&requests[next + 1]),
        "the writer's own turn launched a worker: {}",
        requests[next + 1]
    );
    assert!(mentions(&requests[next + 2], CHILD_RESULT));
    let launches = writer.cards.iter().filter(|c| c.tool == "task").count();
    assert_eq!(launches, 1, "{:?}", writer.cards);
}

/// A model-requested `task` in a turn that another local session woke is refused in words
/// before any card or child request, though a writer is attached to the receiving daemon, and
/// the same daemon launches for that writer's own prompt afterwards.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_another_local_session_woke_cannot_launch_a_worker_with_a_writer_attached() {
    use crate::conformance_27_1_slice3_messages::{model_send, pair};
    use rustain::adapters::daemon::protocol::SessionAccept;
    const WAKE: &str = "S2611-LOCAL-SESSION-WAKE-WITH-A-WORKER";

    let p = pair().await;
    p.ca.allow(&p.b_sel).await;
    p.cb.set_policy(SessionAccept::Allow).await;
    p.b.stub.script(0, task_call(CHILD_PROMPT));
    p.b.stub.script(1, Reply::text("S2611-LOCAL-DONE"));
    let mut a_turn = 0;
    model_send(
        &p.a,
        &p.ca,
        &mut a_turn,
        json!({"session": p.b_sel, "text": WAKE}),
        "S2611-LOCAL-PROMPT",
    )
    .await;
    // B's own model asked for the worker in the turn the message started: its second request
    // carries the refusal, and nothing follows.
    let requests = p.b.stub.wait_for_requests(2, TURN).await;
    p.cb.wait_idle().await;
    assert!(
        mentions(&requests[0], WAKE),
        "the wake is what B's model saw"
    );
    assert_eq!(
        p.b.stub.requests().len(),
        2,
        "nothing ran after the refusal"
    );
    assert!(
        mentions(&requests[1], NOT_THE_OPERATORS_TURN)
            && mentions(&requests[1], "another local session"),
        "{}",
        requests[1]
    );
    assert!(
        p.b.stub
            .requests()
            .iter()
            .all(|request| !is_worker_request(request)),
        "a child agent made a provider request"
    );
    assert_eq!(
        launch_cards(&p.cb.frames_json()),
        0,
        "a launch card reached B's writer"
    );

    // Positive control: B's writer types a prompt and approves the one launch card.
    p.cb.set_auto(true);
    p.b.stub.script(2, task_call(CHILD_PROMPT));
    p.b.stub.script(3, Reply::text(CHILD_RESULT));
    p.b.stub.script(4, Reply::text(PARENT_DONE));
    p.cb.say(PROMPT).await;
    let requests = p.b.stub.wait_for_requests(5, TURN).await;
    assert!(is_worker_request(&requests[3]), "{}", requests[3]);
    assert!(mentions(&requests[4], CHILD_RESULT));
    assert_eq!(
        launch_cards(&p.cb.frames_json()),
        1,
        "exactly the writer's own launch raised a card"
    );
}

/// A model-requested `task` in a turn a paired peer started over the real A2A listener, after
/// the operator consented to that peer, is refused the same way with a writer attached; the
/// writer's own prompt then launches.
#[cfg(feature = "a2a")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_turn_cannot_launch_a_worker_even_with_a_writer_attached() {
    use crate::common::daemon_proc::{DaemonProc, poll_until};
    const PEER_MARKER: &str = "S2611-PEER-OPERATOR-APPROVED-LAUNCH-A-WORKER";

    let stub = Stub::start().await;
    let env = Env::new(&stub);
    std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
    // A drafted reply runs a real model turn (the default mode parks without one).
    std::fs::write(
        env.workspace.join(".rustain/a2a-interaction.toml"),
        "[interaction.defaults]\nresponse_mode = \"notify-and-draft\"\n",
    )
    .unwrap();
    env.write_profile(
        PROFILE,
        &format!(
            "{}\n[tools.config.a2a_server]\nadmission = \"ask\"\nallow_v1 = true\n",
            profile_toml(PROFILE, "coding", None)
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
                PROFILE,
                flag.as_str(),
                "daemon",
                "start",
                "--foreground",
            ],
            false,
        ),
    };
    daemon.wait_ready(&env, START).await;
    poll_until(START, "the A2A listener", || {
        std::net::TcpStream::connect(&address).ok().map(|_| ())
    })
    .await;
    stub.script(0, task_call(CHILD_PROMPT));
    stub.script(1, Reply::text("S2611-PEER-DONE"));
    let mut fx = Fx {
        stub,
        env,
        daemon: Some(daemon),
    };
    let mut writer = fx.writer().await;

    let sent = reqwest::Client::new()
        .post(format!("http://{address}/"))
        .header("A2A-Version", "1.0")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
            "params": {
                "message": {
                    "messageId": "s2611-peer",
                    "role": "ROLE_USER",
                    "parts": [{ "text": PEER_MARKER }],
                    "metadata": {},
                },
                "configuration": { "returnImmediately": true },
            },
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        sent["result"]["task"]["status"]["state"], "TASK_STATE_AUTH_REQUIRED",
        "{sent}"
    );
    assert!(fx.requests().is_empty(), "nothing ran before the consent");
    // The writer answers the peer's consent card and nothing else is asked of it.
    let stub = &fx.stub;
    writer
        .pump(
            "the peer's turn and its refusal",
            |card| (card.tool != "task").then_some(ApprovalOutcome::Once),
            |_| stub.requests().len() >= 2,
        )
        .await;
    let requests = fx.requests();
    assert!(requests.iter().all(|r| mentions(r, PEER_MARKER)));
    assert_no_worker_started(&requests, &writer, "a paired peer's turn");
    assert!(mentions(&requests[1], "a paired peer"), "{}", requests[1]);
    assert_eq!(fx.requests().len(), 2, "nothing ran after the refusal");

    writer_still_launches(&fx.stub, &mut writer, 2).await;
    fx.stop().await;
}

// ───────────────────────────── AC4: writer loss ─────────────────────────────

/// A launch card offered to a writer who then leaves is kept without a timeout and issued
/// again to the next writer; the first writer's connection decides nothing, and the child runs
/// only on the successor's one-call approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_card_offered_before_the_writer_left_is_reissued_to_the_successor() {
    let mut fx = Fx::start("").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut first = fx.writer().await;
    first.say(PROMPT).await;
    // The card is offered; the writer reads it and leaves without deciding.
    first
        .pump(
            "the launch card",
            |_| None,
            |w| w.cards.iter().any(|c| c.complete),
        )
        .await;
    drop(first);
    assert_eq!(
        fx.requests().len(),
        1,
        "nothing started while the card waited"
    );
    let mut second = fx.successor_writer().await;
    second
        .pump(
            "the card reissued",
            |card| (card.tool == "task").then_some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    assert!(
        second
            .cards
            .iter()
            .any(|c| c.tool == "task" && c.input.contains(CHILD_PROMPT))
    );
    assert_eq!(fx.requests().len(), 3);
    assert!(mentions(&fx.requests()[2], CHILD_RESULT));
    fx.stop().await;
}

/// A worker's call first raised with nobody attached is skipped (a read-only call would
/// proceed): nothing is written, no card waits, and the skip is on record for the next attach.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_call_first_raised_with_no_writer_is_skipped_and_noted() {
    let mut fx = Fx::start("").await;
    let target = fx.env.workspace.join("unattended.txt");
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let (held, release) = write_call("w-u", &target, "UNATTENDED").held();
    fx.stub.script(1, held);
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |card| (card.tool == "task").then_some(ApprovalOutcome::Once),
            |w| w.cards.iter().any(|c| c.complete),
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    writer.leave().await;
    let mut mirror = fx.mirror().await;
    release.release();
    mirror
        .pump("the turn", |_| None, |w| w.completes >= 1)
        .await;
    assert!(!target.exists(), "an unattended write ran");
    assert!(
        mentions(&fx.requests()[2], "no client is attached"),
        "the worker was told why: {}",
        fx.requests()[2]
    );
    let late = fx.successor_writer().await;
    assert!(
        late.raw.contains("Skipped: Write needed approval"),
        "the skip is not on record for the next attach"
    );
    fx.stop().await;
}

// ───────────────────────────── AC6: cancel and stop ─────────────────────────────

/// Interrupting the turn while the worker's card is pending closes the card; a late approval
/// of it finds nothing, nothing is written and no further request follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_at_a_pending_worker_card_writes_nothing_and_closes_the_card() {
    let mut fx = Fx::start("").await;
    let target = fx.env.workspace.join("pending.txt");
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, write_call("w-p", &target, "PENDING"));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the worker's card",
            |card| (!card.is_child()).then_some(ApprovalOutcome::Once),
            |w| w.cards.iter().any(|c| c.is_child() && c.complete) && w.active_generation.is_some(),
        )
        .await;
    let card = writer.cards.iter().find(|c| c.is_child()).cloned().unwrap();
    let generation = writer.active_generation.unwrap();
    write_frame(
        &mut writer.stream,
        &ClientFrame::InterruptTurn { generation },
    )
    .await
    .unwrap();
    let closed_id = card.id.clone();
    writer
        .pump(
            "the card to close",
            |_| None,
            |w| w.closed.contains(&closed_id),
        )
        .await;
    // A late yes for the old card grants nothing.
    writer.decide(&card.id, ApprovalOutcome::Once).await;
    writer
        .pump("the stop", |_| None, |w| w.active_generation.is_none())
        .await;
    assert!(!target.exists(), "a cancelled worker's write ran");
    assert_eq!(fx.requests().len(), 2, "no request followed the stop");
    fx.stop().await;
}

/// Stopping the daemon while a launch card waits starts nothing and exits cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_the_daemon_with_a_launch_card_pending_starts_no_worker() {
    let mut fx = Fx::start("").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |_| None,
            |w| w.cards.iter().any(|c| c.complete),
        )
        .await;
    fx.stop().await;
    assert_eq!(fx.requests().len(), 1, "a worker started during the stop");
}

// ───────────────────────────── AC5: limits and the ledger ─────────────────────────────

/// Every usage row under the data directory, one per admitted provider attempt.
fn usage_rows(data: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(data.join("usage")) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            for line in std::fs::read_to_string(&path).unwrap_or_default().lines() {
                if let Ok(row) = serde_json::from_str::<Value>(line) {
                    rows.push(row);
                }
            }
        }
    }
    rows
}

/// One delegation under `[subagents] child_token_limit = limit`: the requests the stub saw and
/// the session ledger's rows. The worker reads a file between its two requests.
async fn limited_run(limit: u64) -> (Vec<Value>, usize, Wire) {
    let mut fx = Fx::start(&format!("[subagents]\nchild_token_limit = {limit}\n")).await;
    let read = json!({"file_path": fx.env.workspace.join("n.txt").to_str().unwrap()});
    std::fs::write(fx.env.workspace.join("n.txt"), "x").unwrap();
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::tool_use("r1", "Read", &read));
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    let rows = usage_rows(&fx.env.data_dir).len();
    fx.stop().await;
    (requests, rows, writer)
}

/// An allowance that cannot cover the worker's request is refused before it is sent: no worker
/// request exists, the parent is told why, and the ledger holds a row for each request that was
/// actually sent and none for the refused one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_the_allowance_cannot_cover_is_refused_before_it_is_sent() {
    let (requests, rows, _) = limited_run(6_000).await;
    assert_eq!(
        requests.len(),
        3,
        "parent, then its two continuations: no worker request"
    );
    assert!(mentions(&requests[1], "was not sent"), "{}", requests[1]);
    assert_eq!(
        rows,
        requests.len(),
        "one row per sent request, none for the refused one"
    );
}

/// With an allowance that covers the worker, both of its requests run and each is charged
/// once: the ledger has exactly one row per request the endpoint received.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_admitted_worker_attempt_is_charged_to_the_session_ledger_once() {
    let (requests, rows, _) = limited_run(12_000).await;
    assert_eq!(requests.len(), 4, "parent, worker twice, parent");
    assert!(mentions(&requests[2], "tool_result"));
    assert_eq!(rows, 4, "a row per attempt, no aggregate beside them");
}

/// Two workers started in one batch run side by side: each is admitted and charged once, and
/// the ledger agrees with what the endpoint received.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_workers_are_each_charged_once() {
    let mut fx = Fx::start("[subagents]\nchild_token_limit = 12000\n").await;
    let (a, b) = (
        json!({"description": "a", "prompt": "S2611-WORKER-A"}),
        json!({"description": "b", "prompt": "S2611-WORKER-B"}),
    );
    fx.stub.script(
        0,
        Reply::tool_batch(&[("t-a", "task", &a), ("t-b", "task", &b)]),
    );
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        count_mentioning(&requests, "S2611-WORKER-A"),
        2,
        "the call and one worker request"
    );
    assert_eq!(count_mentioning(&requests, "S2611-WORKER-B"), 2);
    assert_eq!(usage_rows(&fx.env.data_dir).len(), 4);
    fx.stop().await;
}

// ───────────────────────────── review 26.11 witnesses ─────────────────────────────

/// The config of a daily-capped daemon whose model costs `$0.001` per output token (input is
/// free). The parent's request reserves its `max_tokens` (8192), a worker's its own (4096), and
/// a stub reply of `n` output tokens costs `n` thousand micro-dollars. Every figure below follows
/// from those three.
fn daily_config(cap_micros: u64) -> String {
    format!(
        "[budget]\ndaily_limit_usd = {:.6}\n\n[pricing.\"claude-sonnet-4-6\"]\n\
         input_per_million = 0.0\noutput_per_million = 1000.0\n\
         cache_creation_per_million = 0.0\ncache_read_per_million = 0.0\n",
        cap_micros as f64 / 1_000_000.0
    )
}

/// What the parent's request holds against the day, in micro-dollars.
const PARENT_HOLD: u64 = 8_192_000;
/// A cap the parent's first request fits, a worker after it fits once (not twice), and the
/// parent's continuation after the worker does not (`20_000 + 4_096_000 + 8_192_000 > cap`).
const TIGHT_CAP: u64 = 8_200_000;

/// The holds (not the lock files) the daemons of this data directory have made and not yet
/// settled.
fn hold_files(data: &Path) -> usize {
    std::fs::read_dir(data.join("usage-holds")).map_or(0, |dir| {
        dir.flatten()
            .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
            .count()
    })
}

/// Micro-dollars of output the ledger's rows record (the test model: 1000 per output token).
fn ledger_output_micros(data: &Path) -> u64 {
    usage_rows(data)
        .iter()
        .map(|row| row["usage"]["tokensOut"].as_u64().unwrap_or(0) * 1000)
        .sum()
}

/// The shared wait of a turn the cap ended: the writer was told why.
async fn pump_until_cap_refusal(writer: &mut Wire) {
    writer
        .pump(
            "the refusal of the request the cap does not allow",
            |_| Some(ApprovalOutcome::Once),
            |w| w.raw.contains("daily spend cap would be passed"),
        )
        .await;
}

/// AC5: a daily cap does not refuse the launch. The worker holds its worst case, runs, and its
/// measured spend replaces the hold: the ledger shows one row per attempt, parent's included,
/// inside the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daily_capped_daemon_runs_a_worker_that_fits_and_charges_it_once() {
    let mut fx = Fx::start(&daily_config(20_000_000)).await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    assert_eq!(requests.len(), 3, "parent, worker, parent");
    assert!(is_worker_request(&requests[1]), "the worker ran");
    assert!(mentions(&requests[2], CHILD_RESULT), "{}", requests[2]);
    // A graceful stop waits for every receipt still being written.
    fx.stop().await;
    assert_eq!(usage_rows(&fx.env.data_dir).len(), 3, "one row per attempt");
    assert_eq!(
        ledger_output_micros(&fx.env.data_dir),
        30_000,
        "measured: 20 + 5 + 5 output tokens, not the holds"
    );
    assert_eq!(
        hold_files(&fx.env.data_dir),
        0,
        "every settled attempt's durable hold is gone"
    );
}

/// AC5 / CAP-01: the parent's own requests are held against the same cap. The worker uses what
/// the day has left; the parent's continuation, which would pass the cap together with the
/// worker's measured spend, never reaches the endpoint, and the writer is told why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capped_daemons_parent_continuation_never_passes_the_cap_after_its_worker_spent() {
    let mut fx = Fx::start(&daily_config(TIGHT_CAP)).await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    pump_until_cap_refusal(&mut writer).await;
    let requests = fx.requests();
    assert_eq!(
        requests.len(),
        2,
        "the parent's first request and the worker's; the continuation was never sent"
    );
    assert!(
        is_worker_request(&requests[1]),
        "the worker used the remainder"
    );
    fx.stop().await;
    let spent = ledger_output_micros(&fx.env.data_dir);
    assert_eq!(spent, 25_000, "20 + 5 output tokens, measured");
    assert!(
        spent + PARENT_HOLD > TIGHT_CAP,
        "the refused hold would have passed the cap"
    );
    assert_eq!(
        usage_rows(&fx.env.data_dir).len(),
        2,
        "no row for the request that was not sent"
    );
}

/// AC5 / CAP-01: with no cap configured the same daemon holds nothing and writes no intent: the
/// parent's own request is not gated (the control of the witnesses above).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uncapped_daemon_holds_nothing_for_its_parent_or_its_worker() {
    let mut fx = Fx::start("").await;

    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    assert_eq!(fx.requests().len(), 3);
    assert!(
        !fx.env.data_dir.join("usage-holds").exists(),
        "an uncapped daemon made a durable hold"
    );
    fx.stop().await;
}

/// AC5: under a daily cap a request whose model cannot be priced is never treated as free: it
/// is refused before it is sent, and the writer is told why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capped_daemon_refuses_a_model_it_cannot_price_before_sending() {
    let mut fx =
        Fx::start("model = \"s2611-unpriced-model\"\n\n[budget]\ndaily_limit_usd = 100000.0\n")
            .await;
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the refusal",
            |_| Some(ApprovalOutcome::Once),
            |w| w.raw.contains("the serving model has no price"),
        )
        .await;
    assert_eq!(
        fx.requests().len(),
        0,
        "a request that could not be priced was sent"
    );
    fx.stop().await;
}

/// AC5: two workers started together under a cap that one of them fits: the first holds its
/// worst case (its reply is held back), so the second's request, which would pass the cap
/// together with it, is refused. Only one worker request reaches the endpoint, and the ledger
/// plus the hold never passed the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_workers_cannot_spend_the_same_remainder_of_the_daily_cap() {
    let mut fx = Fx::start(&daily_config(TIGHT_CAP)).await;
    let (a, b) = (
        json!({"description": "a", "prompt": "S2611-WORKER-A"}),
        json!({"description": "b", "prompt": "S2611-WORKER-B"}),
    );
    fx.stub.script(
        0,
        Reply::tool_batch(&[("t-a", "task", &a), ("t-b", "task", &b)]),
    );
    let (held, release) = Reply::text(CHILD_RESULT).held();
    fx.stub.script(1, held);
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    // The admitted worker's request is at the endpoint and held, so its hold stands while the
    // other worker asks: the roster shows one worker still running and the other already ended
    // (a worker still starting is neither, so it is not mistaken for the refused one).
    writer
        .pump(
            "one worker held and the other ended",
            |_| Some(ApprovalOutcome::Once),
            |w| {
                use rustain::domain::models::NodeState;
                w.rosters
                    .last()
                    .and_then(|v| v.rows.as_ref())
                    .is_some_and(|rows| {
                        rows.len() == 2
                            && rows
                                .iter()
                                .filter(|r| r.status == NodeState::Running)
                                .count()
                                == 1
                            && rows.iter().any(|r| {
                                matches!(
                                    r.status,
                                    NodeState::Completed | NodeState::Failed | NodeState::Cancelled
                                )
                            })
                    })
            },
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    assert_eq!(fx.requests().len(), 2, "only one worker request exists");
    release.release();
    pump_until_cap_refusal(&mut writer).await;
    let requests = fx.requests();
    let summary = |r: &Value| {
        [
            PROMPT,
            "S2611-WORKER-A",
            "S2611-WORKER-B",
            CHILD_RESULT,
            "daily spend cap",
        ]
        .map(|marker| mentions(r, marker) as u8)
    };
    assert_eq!(
        requests.len(),
        2,
        "parent and one worker: the second worker and the continuation were refused: {:?}",
        requests.iter().map(summary).collect::<Vec<_>>()
    );
    fx.stop().await;
    assert!(ledger_output_micros(&fx.env.data_dir) <= TIGHT_CAP);
}

/// A worker's request in flight at the endpoint and held there: no row exists for it yet. The
/// caller ends it by interrupting the turn or killing the daemon.
async fn start_held_worker(
    fx: &mut Fx,
) -> (
    Wire,
    rustain::adapters::daemon::protocol::TurnGeneration,
    crate::common::daemon_proc::Release,
) {
    fx.stub.script(0, task_call(CHILD_PROMPT));
    let (held, release) = Reply::text(CHILD_RESULT).held();
    fx.stub.script(1, held);
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |_| Some(ApprovalOutcome::Once),
            |w| w.active_generation.is_some() && w.cards.iter().any(|c| c.complete),
        )
        .await;
    fx.stub.wait_for_requests(2, TURN).await;
    let generation = writer.active_generation.expect("a live turn");
    // Never released: the request is cut off with the process, or by the interrupt.
    (writer, generation, release)
}

/// A later launch the day has no room for, because the attempt that never finished still counts.
async fn assert_the_day_still_holds_the_lost_attempt(fx: &Fx, requests_before: usize) {
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    pump_until_cap_refusal(&mut writer).await;
    assert_eq!(
        fx.requests().len(),
        requests_before,
        "a request the day had no room for was sent"
    );
}

/// AC5: an attempt whose usage is never established (its turn was interrupted) keeps its
/// reservation: the ledger carries its worst case, and a cold restart still counts it. A later
/// request that fits the day only if the attempt had cost nothing is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_attempt_keeps_its_reservation_across_a_restart() {
    let mut fx = Fx::start(&daily_config(12_000_000)).await;
    let (mut writer, generation, _held) = start_held_worker(&mut fx).await;
    write_frame(
        &mut writer.stream,
        &ClientFrame::InterruptTurn { generation },
    )
    .await
    .unwrap();
    writer
        .pump(
            "the stop",
            |_| Some(ApprovalOutcome::Once),
            |w| w.active_generation.is_none(),
        )
        .await;
    drop(writer);
    fx.stop().await;
    let rows = usage_rows(&fx.env.data_dir);
    let worker_rows: Vec<&Value> = rows.iter().filter(|r| !r["child"].is_null()).collect();
    assert_eq!(
        worker_rows.len(),
        1,
        "the interrupted attempt is written once"
    );
    assert_eq!(
        worker_rows[0]["usage"]["tokensOut"].as_u64(),
        Some(4096),
        "its usage was never established, so it is charged its worst case"
    );
    // A cold start: the charge is in the ledger, so the parent's own next request no longer
    // fits (20_000 + 4_096_000 + 8_192_000 > 12_000_000); without it, it would (8_212_000).
    fx.daemon = Some(spawn_daemon_ready(&fx.env, PROFILE, START).await);
    fx.stub.script(2, Reply::text(PARENT_DONE));
    assert_the_day_still_holds_the_lost_attempt(&fx, 2).await;
    fx.stop().await;
}

/// CAP-04: the hold is durable before the request is sent. A daemon killed with the request in
/// flight leaves no row, but the next daemon reconciles the hold into one conservative row
/// (once, for the day the hold was made on), and the day still counts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_in_flight_when_the_daemon_is_killed_is_still_counted_after_the_restart() {
    let mut fx = Fx::start(&daily_config(12_000_000)).await;
    let (writer, _, _held) = start_held_worker(&mut fx).await;
    assert!(
        usage_rows(&fx.env.data_dir)
            .iter()
            .all(|r| r["child"].is_null()),
        "the worker's row does not exist yet"
    );
    assert_eq!(
        hold_files(&fx.env.data_dir),
        1,
        "the worker's hold is durable while its request is in flight"
    );
    drop(writer);
    let mut dead = fx.daemon.take().expect("daemon");
    dead.proc.child.kill().expect("kill the daemon");
    dead.proc.wait_exit(EXIT).await;
    fx.daemon = Some(spawn_daemon_ready(&fx.env, PROFILE, START).await);
    fx.stub.script(2, Reply::text(PARENT_DONE));
    assert_the_day_still_holds_the_lost_attempt(&fx, 2).await;
    let rows = usage_rows(&fx.env.data_dir);
    let worker_rows: Vec<&Value> = rows.iter().filter(|r| !r["child"].is_null()).collect();
    assert_eq!(worker_rows.len(), 1, "reconciled once");
    assert_eq!(worker_rows[0]["usage"]["tokensOut"].as_u64(), Some(4096));
    assert_eq!(worker_rows[0]["provenance"].as_str(), Some("unknown"));
    assert_eq!(
        hold_files(&fx.env.data_dir),
        0,
        "the reconciled hold is gone"
    );
    fx.stop().await;
}

/// F26.11-05 and -12: the daemon offers the launch alone (no spool reader), and a profile that
/// leaves the builtin tools out of its own catalogue cannot delegate at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_launch_is_offered_alone_and_not_to_a_profile_without_builtins() {
    let mut fx = Fx::start("").await;
    fx.stub.script(0, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump("the turn", |_| None, |w| w.completes >= 1)
        .await;
    let names = tool_names(&fx.requests()[0]);
    assert!(names.iter().any(|n| n == "task"));
    assert!(!names.iter().any(|n| n == "read_task_output"), "{names:?}");
    fx.stop().await;

    let profile = profile_toml(PROFILE, "coding", None).replace(
        "adapter = \"composite\"",
        "adapter = \"composite\"\nconfig = { include_builtin = false }",
    );
    let mut fx = Fx::start_profile("", &profile).await;
    fx.stub.script(0, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump("the turn", |_| None, |w| w.completes >= 1)
        .await;
    assert!(
        !tool_names(&fx.requests()[0]).iter().any(|n| n == "task"),
        "a profile without builtin tools was offered a worker that has them"
    );
    fx.stop().await;
}

/// F26.11-06: where the sandbox does not confine the commands a child starts, the worker is
/// not offered a command tool at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_has_no_command_tool_where_the_sandbox_confines_nothing() {
    let mut fx = Fx::start("[sandbox]\nadapter = \"noop\"\n").await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(CHILD_RESULT));
    fx.stub.script(2, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    let parent = tool_names(&requests[0]);
    assert!(parent.iter().any(|n| n == "Bash"), "{parent:?}");
    let worker = requests
        .iter()
        .find(|r| is_worker_request(r))
        .expect("the worker's request");
    let names = tool_names(worker);
    assert!(names.iter().any(|n| n == "Read"), "{names:?}");
    assert!(
        !names.iter().any(|n| n.eq_ignore_ascii_case("bash")),
        "{names:?}"
    );
    fx.stop().await;
}

/// F26.11-03: a worker has no shared-memory or plan tool; the call is refused as an
/// unavailable tool and nothing is written, with a writer attached or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_cannot_write_shared_memory() {
    const MARK: &str = "S2611-MEMORY-MARKER-NEVER-PERSISTED";
    let mut fx = Fx::start("").await;
    let remember = json!({"content": MARK, "fact": MARK, "text": MARK});
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub
        .script(1, Reply::tool_use("m1", "remember", &remember));
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    let second = requests
        .iter()
        .filter(|r| is_worker_request(r))
        .nth(1)
        .expect("second request");
    assert!(
        !tool_names(&requests[1])
            .iter()
            .any(|n| n == "remember" || n == "remember_fact"),
        "the worker is offered a memory tool"
    );
    assert!(
        mentions(second, "\"is_error\":true"),
        "the call was not refused: {second}"
    );
    fx.stop().await;
    let found = std::process::Command::new("grep")
        .args(["-rl", MARK])
        .arg(&fx.env.workspace)
        .arg(&fx.env.data_dir)
        .output()
        .unwrap();
    assert!(
        found.stdout.is_empty(),
        "the marker was persisted: {:?}",
        String::from_utf8_lossy(&found.stdout)
    );
}

// ───────────────────────────── replay confinement (U6) ─────────────────────────────

const CONFINED: &str = "config = { delegation = { leaf_tools = [\"Read\", \"Write\", \"Edit\"] } }";

fn confined_profile() -> String {
    profile_toml(PROFILE, "coding", None).replace(
        "adapter = \"composite\"",
        &format!("adapter = \"composite\"\n{CONFINED}"),
    )
}

/// A profile that narrows the worker to the file tools holds it to them at dispatch, not only in
/// what it advertises: a request for a command is refused whatever the model asks and nothing
/// starts; an unnarrowed profile (the control) offers the command tool and runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_profile_that_narrows_the_worker_holds_it_to_the_file_tools_at_dispatch() {
    const BASH_MARK: &str = "S2611-BASH-RAN-MARK";
    for confined in [true, false] {
        let mut fx = if confined {
            Fx::start_profile("", &confined_profile()).await
        } else {
            Fx::start("").await
        };
        let marker = fx.env.workspace.join("bash-ran.txt");
        let bash = json!({"command": format!("echo {BASH_MARK} > {}", marker.display())});
        fx.stub.script(0, task_call(CHILD_PROMPT));
        fx.stub.script(1, Reply::tool_use("b1", "Bash", &bash));
        fx.stub.script(2, Reply::text(CHILD_RESULT));
        fx.stub.script(3, Reply::text(PARENT_DONE));
        let mut writer = fx.writer().await;
        writer.say(PROMPT).await;
        writer
            .pump(
                "the turn",
                |_| Some(ApprovalOutcome::Once),
                |w| w.completes >= 1,
            )
            .await;
        let requests = fx.requests();
        let mut offered = tool_names(&requests[1]);
        offered.sort();
        if confined {
            // Dispatch first: the scripted call asks for a tool the worker was never offered,
            // and nothing of it may run or be answered as run, whatever was advertised.
            let second = requests
                .iter()
                .filter(|r| is_worker_request(r))
                .nth(1)
                .expect("the worker's second request");
            assert!(
                mentions(second, "\"is_error\":true"),
                "the command was not refused: {second}"
            );
            assert!(!marker.exists(), "a command ran in a confined worker");
            assert_eq!(offered, ["Edit", "Read", "Write"], "the worker's tools");
        } else {
            assert!(offered.iter().any(|n| n == "Bash"), "{offered:?}");
            assert!(marker.exists(), "the control's command did not run");
        }
        fx.stop().await;
    }
}

/// Every process below `root` at this moment (children of any of its threads, and theirs), read
/// from the kernel's own child lists: cheap enough to poll every millisecond.
fn below(root: u32) -> std::collections::BTreeSet<u32> {
    let mut found = std::collections::BTreeSet::new();
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children
                .split_whitespace()
                .filter_map(|c| c.parse::<u32>().ok())
            {
                if found.insert(child) {
                    pending.push(child);
                }
            }
        }
    }
    found
}

/// Drive one delegation whose worker asks for a file tool, and list the processes seen below
/// the daemon between the moment the launch was allowed and the worker's second request (held,
/// so the worker is mid-run after its file call). This is a poll of the daemon's child lists
/// every millisecond, not a trace of births: a child that starts and ends between two polls
/// is missed. What it is sound for is the sandbox's file helper, which lives as long as its
/// daemon and so is there at the last look; the control shows that it is seen.
/// `narrowing` is the profile's `delegation` config. Returns the processes seen that were not
/// there before, whether the file was written, the tools the worker was offered, and whether
/// its file-tool call was refused (an `is_error` result).
async fn worker_file_call_spawns(
    narrowing: &str,
    approve_writes: bool,
) -> (Vec<String>, bool, Vec<String>, bool) {
    let profile = profile_toml(PROFILE, "coding", None).replace(
        "adapter = \"composite\"",
        &format!("adapter = \"composite\"\nconfig = {{ delegation = {{ {narrowing} }} }}"),
    );
    let mut fx = Fx::start_profile("", &profile).await;
    let daemon_pid = fx.daemon.as_ref().expect("daemon").proc.child.id();
    let target = fx.env.workspace.join("late.txt");
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, write_call("w", &target, "LATE"));
    let (held, release) = Reply::text(CHILD_RESULT).held();
    fx.stub.script(2, held);
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the launch card",
            |_| None,
            |w| w.cards.iter().any(|c| c.complete),
        )
        .await;
    let before = below(daemon_pid);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poller = tokio::spawn({
        let stop = stop.clone();
        let before = before.clone();
        async move {
            let mut seen = std::collections::BTreeMap::new();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                for id in below(daemon_pid).difference(&before) {
                    seen.entry(*id).or_insert_with(|| {
                        String::from_utf8_lossy(
                            &std::fs::read(format!("/proc/{id}/cmdline")).unwrap_or_default(),
                        )
                        .replace('\0', " ")
                    });
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            seen
        }
    });
    let card = writer
        .cards
        .iter()
        .find(|c| c.complete)
        .expect("card")
        .id
        .clone();
    writer.decide(&card, ApprovalOutcome::Once).await;
    if approve_writes {
        // The worker's own write card (two cards in all), answered once.
        writer
            .pump(
                "the worker's write card",
                |_| Some(ApprovalOutcome::Once),
                |w| w.cards.iter().filter(|c| c.complete).count() >= 2,
            )
            .await;
    }
    fx.stub.wait_for_requests(3, TURN).await;
    // The last look, with the worker mid-run.
    let last: Vec<u32> = below(daemon_pid).difference(&before).copied().collect();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut seen = poller.await.expect("poller");
    for id in last {
        seen.entry(id).or_insert_with(|| {
            String::from_utf8_lossy(
                &std::fs::read(format!("/proc/{id}/cmdline")).unwrap_or_default(),
            )
            .replace('\0', " ")
        });
    }
    let requests = fx.requests();
    let mut offered = tool_names(&requests[1]);
    offered.sort();
    let written = target.exists();
    let refused = mentions(&requests[2], "\"is_error\":true");
    release.release();
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    fx.stop().await;
    (
        seen.into_iter()
            .map(|(id, cmd)| format!("{id}: {cmd}"))
            .collect(),
        written,
        offered,
        refused,
    )
}

/// AC9: a worker whose profile gives it no tool (`leaf_tools = "none"`, what `rustain try`
/// writes for hq) is offered none, refuses a file tool the model asks for at dispatch, writes
/// nothing, and no process is seen below the daemon (a poll, see `worker_file_call_spawns`).
/// The control is the same flow with the file tools granted: it must be seen to start the
/// sandbox's helper (where the host enforces the workspace at all).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_with_no_tools_is_offered_none_and_starts_no_process() {
    let (started, written, offered, refused) =
        worker_file_call_spawns("leaf_tools = \"none\"", false).await;
    assert!(refused, "the file tool was not refused at dispatch");
    assert!(
        offered.is_empty(),
        "the worker was offered tools: {offered:?}"
    );
    assert!(!written, "a worker with no tools wrote a file");
    assert!(
        started.is_empty(),
        "the worker started a process: {started:?}"
    );
    if rustain::adapters::sandbox::landlock::require_landlock(
        "a_worker_with_no_tools_is_offered_none_and_starts_no_process",
        rustain::adapters::sandbox::landlock::MIN_ABI,
    ) {
        let (started, written, offered, _) =
            worker_file_call_spawns("leaf_tools = [\"Read\", \"Write\", \"Edit\"]", true).await;
        assert_eq!(
            offered,
            ["Edit", "Read", "Write"].map(String::from),
            "control tools"
        );
        assert!(written, "control: the granted file tool did not run");
        assert!(
            !started.is_empty(),
            "control: the file tool started no helper, so the record sees nothing"
        );
    }
}

/// A profile that turns delegation off offers no `task`, and a model that calls one anyway
/// starts nothing; a launch of a plain worker with a blank prompt is refused at dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegation_off_starts_nothing_and_a_blank_launch_is_refused_at_dispatch() {
    let off = profile_toml(PROFILE, "coding", None).replace(
        "adapter = \"composite\"",
        "adapter = \"composite\"\nconfig = { delegation = { enabled = false } }",
    );
    let mut fx = Fx::start_profile("", &off).await;
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let requests = fx.requests();
    assert!(!tool_names(&requests[0]).iter().any(|n| n == "task"));
    assert_eq!(requests.len(), 2, "an unexpected worker request");
    fx.stop().await;

    let mut fx = Fx::start("").await;
    for (index, input) in [
        json!({"description": "d", "prompt": "  "}),
        json!({"description": 3, "prompt": "p"}),
    ]
    .into_iter()
    .enumerate()
    {
        fx.stub
            .script(index * 2, Reply::tool_use("blank", "task", &input));
        fx.stub.script(index * 2 + 1, Reply::text(PARENT_DONE));
    }
    let mut writer = fx.writer().await;
    for turn in 1..=2 {
        writer.say(PROMPT).await;
        writer
            .pump(
                "the turn",
                |_| Some(ApprovalOutcome::Once),
                |w| w.completes >= turn,
            )
            .await;
    }
    let requests = fx.requests();
    assert_eq!(requests.len(), 4, "an unexpected worker request");
    assert!(mentions(&requests[1], "non-empty text"), "{}", requests[1]);
    assert!(mentions(&requests[3], "non-empty text"), "{}", requests[3]);
    fx.stop().await;
}

/// A narrowing the daemon cannot read is not guessed at: the daemon does not start with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_narrowing_the_daemon_cannot_read_is_refused_at_boot() {
    for bad in [
        "config = { delegation = { leaf_tools = [] } }",
        "config = { delegation = { leaf_tools = \"all\" } }",
        "config = { delegation = { leaf_tools = [\"Read\", 7] } }",
        "config = { delegation = { leaf_tools = [\"Read\"], isolate = true } }",
        "config = { delegation = { enabled = \"no\" } }",
    ] {
        let profile = profile_toml(PROFILE, "coding", None).replace(
            "adapter = \"composite\"",
            &format!("adapter = \"composite\"\n{bad}"),
        );
        let stub = Stub::start().await;
        let env = Env::new(&stub);
        env.write_profile(PROFILE, &profile);
        let mut daemon = env.spawn_daemon_foreground(PROFILE);
        let status = daemon.proc.wait_exit_opt(START).await;
        assert!(
            status.is_some_and(|status| !status.success()),
            "the daemon did not refuse `{bad}`: {status:?}\n{}",
            daemon.proc.diagnostics()
        );
        assert!(
            daemon
                .proc
                .diagnostics()
                .contains("tools.config.delegation"),
            "{}",
            daemon.proc.diagnostics()
        );
    }
}

fn pid_alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| !stat.contains(") Z"))
            .unwrap_or(false)
}

/// F26.11-06: a command the worker started in the background does not outlive the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_commands_background_process_does_not_outlive_the_command() {
    let mut fx = Fx::start("").await;
    let pidfile = fx.env.workspace.join("bg.pid");
    let command = format!("sleep 300 & echo $! > {}; echo started", pidfile.display());
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(
        1,
        Reply::tool_use("b1", "Bash", &json!({"command": command})),
    );
    fx.stub.script(2, Reply::text(CHILD_RESULT));
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    crate::common::daemon_proc::poll_until(
        Duration::from_secs(10),
        "the background process to end",
        || (!pid_alive(pid)).then_some(()),
    )
    .await;
    fx.stop().await;
}

/// F26.11-06: interrupting the turn ends the command the worker is running, and the stop is
/// not reported complete before that is proved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupting_the_turn_ends_the_workers_running_command() {
    let mut fx = Fx::start("").await;
    let pidfile = fx.env.workspace.join("run.pid");
    let command = format!("echo $$ > {}; exec sleep 300", pidfile.display());
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(
        1,
        Reply::tool_use("b2", "Bash", &json!({"command": command})),
    );
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    writer
        .pump(
            "the command's card",
            |_| Some(ApprovalOutcome::Once),
            |w| w.cards.iter().any(|c| c.is_child() && c.complete) && w.active_generation.is_some(),
        )
        .await;
    crate::common::daemon_proc::poll_until(Duration::from_secs(20), "the command to run", || {
        std::fs::read_to_string(&pidfile)
            .is_ok_and(|t| !t.trim().is_empty())
            .then_some(())
    })
    .await;
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(pid));
    let generation = writer.active_generation.expect("a live turn");
    write_frame(
        &mut writer.stream,
        &ClientFrame::InterruptTurn { generation },
    )
    .await
    .unwrap();
    writer
        .pump("the stop", |_| None, |w| w.active_generation.is_none())
        .await;
    assert!(
        !pid_alive(pid),
        "the worker's command outlived the interrupted turn"
    );
    fx.stop().await;
}

/// F26.11-09: a priced worker with no allowance still shows its measured spend on the roster.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uncapped_priced_worker_shows_its_measured_spend() {
    let config =
        "[pricing.\"claude-sonnet-4-6\"]\ninput_per_million = 3.0\noutput_per_million = 15.0\n";
    let mut fx = Fx::start(config).await;
    std::fs::write(fx.env.workspace.join("n.txt"), "x").unwrap();
    let read = json!({"file_path": fx.env.workspace.join("n.txt").to_str().unwrap()});
    fx.stub.script(0, task_call(CHILD_PROMPT));
    fx.stub.script(1, Reply::tool_use("r1", "Read", &read));
    let (held, release) = Reply::text(CHILD_RESULT).held();
    fx.stub.script(2, held);
    fx.stub.script(3, Reply::text(PARENT_DONE));
    let mut writer = fx.writer().await;
    writer.say(PROMPT).await;
    fx.stub.wait_for_requests(1, TURN).await;
    writer
        .pump(
            "the worker's measured spend",
            |_| Some(ApprovalOutcome::Once),
            |w| {
                w.control
                    .as_ref()
                    .and_then(|v| v.rows.as_ref())
                    .is_some_and(|rows| {
                        rows.iter().any(|r| {
                            !r.remote && r.spend.as_deref().is_some_and(|s| s.contains('$'))
                        })
                    })
            },
        )
        .await;
    release.release();
    writer
        .pump(
            "the turn",
            |_| Some(ApprovalOutcome::Once),
            |w| w.completes >= 1,
        )
        .await;
    fx.stop().await;
}
