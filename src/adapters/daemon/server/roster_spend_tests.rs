//! Story 26.5 AC2, through the daemon's front door: what each agent's spend says on the roster
//! an attached writer is sent, and on the tab that roster fills.
//!
//! The daemon is the production one below the process: `AttachServer::run` on a Unix socket, a
//! signed trusted-local attach, a real `NodeTree` whose children hold real `ChildSpend`
//! allowances that real reservations are made against and settled, and a status host that
//! collects what paired reporters choose to say (the reporters are real status hosts too). The
//! frames are read off the socket and handed to the client's own `apply_view`; the words are the
//! ones the Agents tab paints. Absence is proven against rows that are there, never by sleeping;
//! the timeout is a hang guard.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use serde_json::Value;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adapters::daemon::protocol::{
    AttachMode, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
};
use crate::adapters::daemon::roster_status::{
    StatusEffect, StatusGrant, StatusGround, StatusHost, StatusPolicy,
};
use crate::adapters::daemon::server::AttachServer;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::rap::{
    AgentSigner, StatusOp, StatusReply, StatusSession, StatusState, StatusSummary,
};
use crate::adapters::share::clock::{ShareClock, Tick};
use crate::adapters::tui::mission_control::roster_rows::attached_list;
use crate::adapters::tui::roster_client::apply_view;
use crate::adapters::tui::state::TuiState;
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::roster::{PairFact, RosterRow, RosterView};
use crate::domain::models::usage::TokenUsage;
use crate::domain::models::{
    AgentId, AgentMetrics, AppConfig, CapabilityTokenId, Conversation, NodeState, PeerId,
    PortDimension, pricing::PricingConfig,
};
use crate::infrastructure::subagent::{
    AgentHandle, ChildBudgetPolicy, ChildSpend, MailboxBudget, NodeTree, Reservation,
};

const DEADLINE: Duration = Duration::from_secs(20);

fn at(seconds: u64) -> Tick {
    Tick::at([9; 16], seconds * 1_000_000_000)
}

struct Fixed;

impl ShareClock for Fixed {
    fn now(&self) -> Tick {
        at(1)
    }
}

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&[seed; 32]).expect("a peer id")
}

struct Ground {
    policy: StatusPolicy,
    paired: Vec<PeerId>,
}

impl StatusGround for Ground {
    fn policy(&self) -> StatusPolicy {
        self.policy.clone()
    }

    fn paired(&self, peer: &PeerId) -> bool {
        self.paired.contains(peer)
    }
}

fn grant(peer: &PeerId, session: &StatusSession, cost: bool) -> StatusGrant {
    StatusGrant {
        peer: peer.clone(),
        session: session.clone(),
        cost,
    }
}

/// Three paired servers that report to this daemon, and the daemon's collector for them.
struct Peers {
    session: StatusSession,
    daemon: PeerId,
    collector: Arc<StatusHost>,
    /// The reporters, each with the seed of its id.
    reporters: Vec<(PeerId, StatusHost)>,
}

impl Peers {
    /// `prices[i]` is whether reporter `i` lets its price travel; the collector asks for every
    /// price either way.
    fn new(prices: &[bool]) -> Self {
        let session = StatusSession::parse("srv-1").expect("a session");
        let daemon = peer(200);
        let ids: Vec<PeerId> = (0..prices.len()).map(|n| peer(10 + n as u8)).collect();
        let collector = Arc::new(StatusHost::new(Arc::new(Ground {
            policy: StatusPolicy {
                report: Vec::new(),
                collect: ids.iter().map(|id| grant(id, &session, true)).collect(),
            },
            paired: ids.clone(),
        })));
        let reporters = ids
            .into_iter()
            .zip(prices)
            .map(|(id, priced)| {
                let host = StatusHost::new(Arc::new(Ground {
                    policy: StatusPolicy {
                        report: vec![grant(&daemon, &session, *priced)],
                        collect: Vec::new(),
                    },
                    paired: vec![daemon.clone()],
                }));
                (id, host)
            })
            .collect();
        Self {
            session,
            daemon,
            collector,
            reporters,
        }
    }

    fn report(&self, who: usize, summary: StatusSummary) {
        self.reporters[who]
            .1
            .publish(self.session.clone(), 1, summary);
    }

    /// Carry every frame either side owes now, once, in both directions.
    fn pump(&self) {
        let now = at(1);
        for owed in self.collector.due(now) {
            let StatusOp::Subscribe(scope) = owed.op else {
                continue;
            };
            let (_, reporter) = self
                .reporters
                .iter()
                .find(|(id, _)| *id == owed.to)
                .expect("a known reporter");
            let reply = reporter.subscribe(&self.daemon, &scope, now);
            self.collector.snapshot(&owed.to, &scope, reply, now);
        }
        for (id, reporter) in &self.reporters {
            for owed in reporter.due(now) {
                if let StatusOp::Report(update) = owed.op {
                    let (session, epoch) = (update.session.clone(), update.epoch);
                    let reply = match self.collector.apply(id, update, now) {
                        StatusEffect::Held(_) => StatusReply::Accepted,
                        StatusEffect::Refused(why) => StatusReply::Refused(why),
                    };
                    reporter.reported(&self.daemon, &session, epoch, reply);
                }
            }
        }
    }
}

fn working(spend: Option<u64>, allowance: Option<u64>) -> StatusSummary {
    StatusSummary {
        state: StatusState::Working,
        reason: None,
        spend,
        allowance,
    }
}

fn pricing() -> HashMap<String, PricingConfig> {
    HashMap::from([(
        "m".to_owned(),
        PricingConfig {
            input_per_million: 0.5,
            output_per_million: 2.0,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        },
    )])
}

fn tokens_in(count: u32) -> TokenUsage {
    TokenUsage {
        tokens_in: count,
        tokens_out: 0,
        parent_ctx: 0,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        reasoning_tokens: None,
    }
}

/// One settled operation of `count` input tokens on the route the table prices (`m`): half a
/// micro-dollar per token.
fn settle_priced(spend: &Arc<ChildSpend>, count: u32) {
    spend
        .reserve("p", "m", u64::from(count), 0)
        .expect("the allowance covers it")
        .settle(Some(&tokens_in(count)));
}

struct Daemon {
    server: Arc<AttachServer>,
    tree: NodeTree,
    path: std::path::PathBuf,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    _workspace: tempfile::TempDir,
}

impl Daemon {
    async fn start(status: Option<Arc<StatusHost>>, pairs: Vec<PairFact>) -> Self {
        let workspace = tempfile::tempdir().expect("daemon workspace");
        let ws = workspace.path().to_path_buf();
        let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
            ws.clone(),
            Arc::new(ArcSwap::from_pointee(AppConfig::default())),
            Arc::new(NoOpMemory),
            Arc::new(NoOpStorage),
            Arc::new(NoOpSecurity),
            Arc::new(NoOpPersona),
            Arc::new(crate::adapters::rap::PeerTopicStore::new()),
            Box::new(|| {
                Err(AdapterCompositionError::UnknownAdapter {
                    port: PortDimension::Tools,
                    name: "no runtime in a roster test".into(),
                    available: vec![],
                })
            }),
        ));
        let (domain_tx, domain_rx) = mpsc::unbounded_channel();
        let tree = NodeTree::with_event_tx(domain_tx.clone(), Arc::new(|| 1_700_000_000_000));
        let server = AttachServer::new_with_node_tree(
            core,
            Arc::new(tokio::sync::Mutex::new(Conversation {
                id: "s265-spend".into(),
                ..Default::default()
            })),
            domain_tx,
            tree.clone(),
        );
        assert!(server.bind_roster(ws.clone(), status, Arc::new(Fixed)));
        server.roster.set_pairs_for_test(pairs);
        let path = ws.join("daemon.sock");
        let listener = UnixListener::bind(&path).expect("bind the attach socket");
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(
            listener,
            domain_rx,
            None,
            None,
            shutdown.child_token(),
        ));
        Self {
            server,
            tree,
            path,
            shutdown,
            task,
            _workspace: workspace,
        }
    }

    /// An owned child of the daemon, working, under `parent`.
    async fn child(
        &self,
        name: &str,
        parent: &AgentId,
        spend: Option<&Arc<ChildSpend>>,
    ) -> AgentId {
        let id = AgentId::new();
        let (command_tx, _rx) = mpsc::channel(8);
        let (status_tx, _status_rx) = tokio::sync::watch::channel(NodeState::Created);
        let (_metrics_tx, metrics_rx) = tokio::sync::watch::channel(AgentMetrics::default());
        let handle = AgentHandle {
            agent_id: id.clone(),
            token: CapabilityTokenId::nil(),
            command_tx,
            cancel_token: CancellationToken::new(),
            depth: 1,
            subagent_type: name.to_owned(),
            spawned_at: 1_700_000_000_000,
            status: status_tx,
            metrics: metrics_rx,
            isolated: false,
            mailbox_budget: MailboxBudget::new(),
        };
        if let Some(spend) = spend {
            self.tree.attach_spend(&id, Arc::clone(spend)).await;
        }
        self.tree
            .register(id.clone(), parent.clone(), handle)
            .await
            .expect("register");
        self.tree.set_state(&id, NodeState::Running).await;
        id
    }

    /// Connect and attach: the whole handshake is bounded by one deadline.
    async fn attach(&self, read_only: bool) -> UnixStream {
        tokio::time::timeout(DEADLINE, async {
            let mut stream = UnixStream::connect(&self.path)
                .await
                .expect("connect the daemon");
            let signer =
                AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[77; 32]));
            {
                let (mut reader, mut writer) = stream.split();
                answer_attach_challenge(
                    &mut reader,
                    &mut writer,
                    read_only,
                    ConnectionTier::TrustedLocal,
                    &signer,
                )
                .await
                .expect("signed attach");
            }
            match next_frame(&mut stream).await {
                DaemonFrame::AttachAck { granted_mode, .. } => assert_eq!(
                    granted_mode,
                    if read_only {
                        AttachMode::ReadOnly
                    } else {
                        AttachMode::ReadWrite
                    }
                ),
                other => panic!("AttachAck expected, got {other:?}"),
            }
            stream
        })
        .await
        .expect("attach deadline")
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(DEADLINE, self.task)
            .await
            .expect("attach server stops")
            .expect("attach server task");
    }
}

/// The next frame on `stream` as the JSON the daemon wrote, before any type has read it, and
/// as the type reads it. No deadline of its own: the caller holds one for the whole wait, since
/// a deadline per frame does not bound a stream of frames that never match.
async fn next_raw(stream: &mut UnixStream) -> (Value, DaemonFrame) {
    let raw = read_frame::<_, Value>(stream)
        .await
        .expect("decode a daemon frame")
        .expect("the connection is open");
    let frame = serde_json::from_value(raw.clone()).expect("the frame is a daemon frame");
    (raw, frame)
}

async fn next_frame(stream: &mut UnixStream) -> DaemonFrame {
    next_raw(stream).await.1
}

/// The next roster the daemon sends on `stream`: what the client types read of it, and the
/// `view` object exactly as it was on the wire. One deadline bounds the whole wait.
async fn next_roster(stream: &mut UnixStream) -> (RosterView, Value) {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let (raw, frame) = next_raw(stream).await;
            if let DaemonFrame::Roster { view } = frame {
                return (view, raw["roster"]["view"].clone());
            }
        }
    })
    .await
    .expect("a roster frame before the deadline")
}

/// The first roster the daemon sends after a refresh that `settled` holds of, under one
/// deadline.
async fn refreshed(
    daemon: &Daemon,
    stream: &mut UnixStream,
    settled: impl Fn(&RosterView) -> bool,
) -> RosterView {
    daemon.server.refresh_roster().await;
    tokio::time::timeout(DEADLINE, async {
        loop {
            let (view, _) = next_roster(stream).await;
            if settled(&view) {
                return view;
            }
        }
    })
    .await
    .expect("a settled roster before the deadline")
}

/// What a read-only mirror may be sent of `whole`: the counts and the two counters, and
/// nothing else, exactly as written on the wire.
fn assert_mirror_is_counts_only(wire: &Value, whole: &RosterView) {
    let fields = wire.as_object().expect("the view is an object");
    for (name, value) in fields {
        match name.as_str() {
            "epoch" | "seq" | "tally" | "omitted" => {}
            // Absent or null: no row, key, label, target or amount.
            "rows" | "targets" => assert!(value.is_null(), "the mirror was sent {name}: {wire}"),
            other => panic!("the mirror was sent an unmodeled field {other}: {wire}"),
        }
    }
    let tally = &wire["tally"];
    let counted = |name: &str| tally[name].as_u64().expect("a count");
    assert_eq!(
        tally.as_object().map(serde_json::Map::len),
        Some(5),
        "the tally is the five counts: {wire}"
    );
    assert_eq!(counted("total"), whole.tally.total as u64, "{wire}");
    assert_eq!(counted("needsYou"), whole.tally.needs_you as u64, "{wire}");
    assert_eq!(counted("waiting"), whole.tally.waiting as u64, "{wire}");
    assert_eq!(counted("working"), whole.tally.working as u64, "{wire}");
    assert_eq!(counted("finished"), whole.tally.finished as u64, "{wire}");
    assert_eq!(wire["omitted"].as_u64().unwrap_or(0), 0, "{wire}");
    for private in ["$", "alpha", "peer-reported", "tokens of", "srv-"] {
        assert!(
            !wire.to_string().contains(private),
            "the mirror was sent {private}: {wire}"
        );
    }
}

fn row<'a>(view: &'a RosterView, label: &str) -> &'a RosterRow {
    view.rows
        .as_ref()
        .expect("the writer is sent rows")
        .iter()
        .find(|row| row.label == label)
        .unwrap_or_else(|| panic!("no row {label}"))
}

fn spend<'a>(view: &'a RosterView, label: &str) -> Option<&'a str> {
    row(view, label).spend.as_deref()
}

/// The words of `label`'s row as the tab paints them from what it holds, standing and narrow.
fn painted(state: &TuiState, label: &str) -> (String, String) {
    let list = attached_list(&state.roster);
    let found = list
        .rows
        .iter()
        .find(|row| row.text.starts_with(&format!("{label} ")))
        .unwrap_or_else(|| panic!("no painted row {label}"));
    (
        found.text.clone(),
        found.compact.clone().expect("a narrow form"),
    )
}

/// A child with an account, cost-capped at `cap` micro-dollars.
fn capped(cap: u64) -> Arc<ChildSpend> {
    let policy = ChildBudgetPolicy::new(None, Some(cap), pricing()).expect("a cap");
    ChildSpend::new(&policy, None)
}

#[tokio::test(flavor = "multi_thread")]
async fn each_agent_shows_only_its_own_attributed_spend_in_its_own_units_and_nothing_it_did_not_report()
 {
    let peers = Peers::new(&[true, false, true]);
    let pairs = ["srv-priced", "srv-unpriced", "srv-zero"]
        .iter()
        .zip(&peers.reporters)
        .map(|(label, (id, _))| PairFact {
            peer: id.as_str().to_owned(),
            label: (*label).to_owned(),
        })
        .collect();
    let daemon = Daemon::start(Some(Arc::clone(&peers.collector)), pairs).await;
    let root = AgentId::root();

    // Two children with different paid operations: one under a $2.00 cost cap, one with a
    // price but no cap.
    let alpha = capped(2_000_000);
    settle_priced(&alpha, 840_000);
    let bravo = ChildSpend::new(&ChildBudgetPolicy::measure_only(pricing()), None);
    settle_priced(&bravo, 360_000);
    // A token-only allowance on a route with no price: tokens stay tokens, never a guessed cost.
    let charlie = ChildSpend::new(
        &ChildBudgetPolicy::new(Some(50_000), None, pricing()).expect("a cap"),
        None,
    );
    charlie
        .reserve("p", "unpriced-model", 1_200, 0)
        .expect("the tokens are covered")
        .settle(Some(&tokens_in(1_200)));
    // An account that settled nothing, and a child with no account at all.
    let delta = capped(2_000_000);
    // An operation in flight: the reservation holds the worst case, which is not spend.
    let foxtrot = capped(2_000_000);
    let held_foxtrot: Reservation = foxtrot.reserve("p", "m", 840_000, 0).expect("reserved");
    // A settled operation with a second one in flight beside it.
    let golf = capped(2_000_000);
    settle_priced(&golf, 400_000);
    let held_golf: Reservation = golf.reserve("p", "m", 840_000, 0).expect("reserved");
    // An operation whose usage was never established: charged whole, said apart.
    let hotel = capped(2_000_000);
    drop(hotel.reserve("p", "m", 100_000, 0).expect("reserved"));
    // A parent that spent, and a child nested under it that spent more: the parent's row keeps
    // its own, the child's is its own, and nothing is counted twice.
    let india = capped(2_000_000);
    settle_priced(&india, 200_000);
    let juliet = ChildSpend::new(
        &ChildBudgetPolicy::new(None, Some(2_000_000), pricing()).expect("a cap"),
        Some(Arc::clone(&india)),
    );
    settle_priced(&juliet, 400_000);

    daemon.child("alpha", &root, Some(&alpha)).await;
    daemon.child("bravo", &root, Some(&bravo)).await;
    daemon.child("charlie", &root, Some(&charlie)).await;
    daemon.child("delta", &root, Some(&delta)).await;
    daemon.child("echo", &root, None).await;
    daemon.child("foxtrot", &root, Some(&foxtrot)).await;
    daemon.child("golf", &root, Some(&golf)).await;
    daemon.child("hotel", &root, Some(&hotel)).await;
    let parent = daemon.child("india", &root, Some(&india)).await;
    daemon.child("juliet", &parent, Some(&juliet)).await;

    // What the paired servers say: a price they let travel, none they keep to themselves, and a
    // known zero.
    peers.report(0, working(Some(420_000), Some(2_000_000)));
    peers.report(1, working(Some(999_000), None));
    peers.report(2, working(Some(0), None));
    peers.pump();

    // The roster the daemon holds now is what an attach is sent first.
    daemon.server.refresh_roster().await;
    let mut writer = daemon.attach(false).await;
    let (view, _) = next_roster(&mut writer).await;
    // The tab the writer's frames fill: one state for the whole test, so that a withdrawn price
    // is seen to leave a row that showed it.
    let mut tab = TuiState::new(80, 24);
    assert!(apply_view(&mut tab, view.clone()));
    // A read-only mirror attached from the first frame is told the count and nothing else.
    let mut first_mirror = daemon.attach(true).await;
    let (counts, wire) = next_roster(&mut first_mirror).await;
    assert!(counts.rows.is_none() && counts.targets.is_none(), "{wire}");
    assert_eq!(
        view.tally.total, 13,
        "premise: thirteen agents, ten children and three paired servers"
    );
    assert_mirror_is_counts_only(&wire, &view);

    // Two children, each its own spend against its own effective allowance.
    assert_eq!(spend(&view, "alpha"), Some("$0.42 of $2.00"));
    assert_eq!(
        spend(&view, "bravo"),
        Some("$0.18"),
        "priced, no cap: spend only"
    );
    assert_eq!(
        spend(&view, "charlie"),
        Some("1200 tokens of 50000"),
        "a token allowance keeps its unit"
    );
    // Absent data is absent: no spend, never a zero or a guess.
    assert_eq!(
        spend(&view, "delta"),
        None,
        "an account that settled nothing"
    );
    assert_eq!(spend(&view, "echo"), None, "a child with no account");
    // A reservation is not spend.
    assert_eq!(spend(&view, "foxtrot"), None, "only an operation in flight");
    assert_eq!(
        spend(&view, "golf"),
        Some("$0.20 of $2.00"),
        "settled, not reserved"
    );
    // An operation charged but not measured is said apart: the whole reservation, at the route's
    // highest applicable rate (100,000 tokens at 0.625 per token is 62,500 micro-dollars).
    assert_eq!(spend(&view, "hotel"), Some("charged $0.06, not measured"));
    // A parent's figures are its own: the nested child's $0.20 is not in the parent's $0.10.
    assert_eq!(spend(&view, "india"), Some("$0.10 of $2.00"));
    assert_eq!(spend(&view, "juliet"), Some("$0.20 of $1.90"));

    // A peer says its own price, as its claim; it keeps what it keeps; a known zero is a zero.
    assert_eq!(
        spend(&view, "srv-priced"),
        Some("$0.42 of $2.00 (peer-reported)")
    );
    assert_eq!(
        spend(&view, "srv-unpriced"),
        None,
        "a price the peer did not let travel is not guessed"
    );
    assert_eq!(spend(&view, "srv-zero"), Some("$0.00 (peer-reported)"));
    assert!(row(&view, "srv-priced").remote && !row(&view, "alpha").remote);

    // The words of the tab: the spend on the row, `spend not reported` where there is none, and
    // the narrow form.
    for (label, words) in [
        ("alpha", "$0.42 of $2.00"),
        ("bravo", "$0.18"),
        ("golf", "$0.20 of $2.00"),
        ("juliet", "$0.20 of $1.90"),
        ("srv-priced", "$0.42 of $2.00 (peer-reported)"),
    ] {
        let (text, compact) = painted(&tab, label);
        assert!(text.contains(&format!("\u{B7} {words}")), "{label}: {text}");
        assert!(compact.contains(words), "{label}: {compact}");
    }
    for label in ["delta", "echo", "foxtrot", "srv-unpriced"] {
        let (text, compact) = painted(&tab, label);
        assert!(text.contains("spend not reported"), "{label}: {text}");
        assert!(compact.contains("spend n/r"), "{label}: {compact}");
        assert!(!text.contains('$'), "{label} invented an amount: {text}");
    }

    // The operation in flight settles: its row now says what it measured, and the one beside
    // it moves by exactly that.
    let (mut foxtrot_op, mut golf_op) = (held_foxtrot, held_golf);
    foxtrot_op.settle(Some(&tokens_in(840_000)));
    golf_op.settle(Some(&tokens_in(840_000)));
    let view = refreshed(&daemon, &mut writer, |view| {
        spend(view, "foxtrot").is_some()
    })
    .await;
    assert_eq!(spend(&view, "foxtrot"), Some("$0.42 of $2.00"));
    assert_eq!(spend(&view, "golf"), Some("$0.62 of $2.00"));

    // The peer withdraws its price while its status stays live: the amount goes at once, the
    // agent stays, and no local figure moves.
    peers.report(0, working(None, None));
    peers.pump();
    let view = refreshed(&daemon, &mut writer, |view| {
        spend(view, "srv-priced").is_none()
    })
    .await;
    assert_eq!(
        spend(&view, "srv-priced"),
        None,
        "the withdrawn amount is gone"
    );
    // The tab that showed the price stops showing it when the withdrawn frame is applied to it.
    let (before, _) = painted(&tab, "srv-priced");
    assert!(
        before.contains("$0.42 of $2.00 (peer-reported)"),
        "{before}"
    );
    assert!(apply_view(&mut tab, view.clone()));
    let (after, compact) = painted(&tab, "srv-priced");
    assert!(
        after.contains("spend not reported") && !after.contains('$'),
        "{after}"
    );
    assert!(compact.contains("spend n/r"), "{compact}");
    assert!(painted(&tab, "alpha").0.contains("$0.42 of $2.00"));
    assert_eq!(
        view.rows.as_ref().map(Vec::len),
        Some(13),
        "the agent stays"
    );
    assert_eq!(spend(&view, "alpha"), Some("$0.42 of $2.00"));
    assert_eq!(spend(&view, "srv-zero"), Some("$0.00 (peer-reported)"));

    // A read-only mirror is told a count, not a name and not an amount.
    let mut mirror = daemon.attach(true).await;
    let (counts, wire) = next_roster(&mut mirror).await;
    assert!(counts.rows.is_none() && counts.targets.is_none(), "{wire}");
    assert_mirror_is_counts_only(&wire, &view);
    daemon.stop().await;
}
