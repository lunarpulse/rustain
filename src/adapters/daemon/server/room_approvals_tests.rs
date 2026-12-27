//! Story 28.5 on the waiting host, against its real parts: a real room store on a disk, a real
//! `RoomHost`, the real approval runtime's pending table and the real `RoomApprovals` that
//! publishes the waits and judges the creator's request at the effect. Kira is the creator,
//! Mina is this host, Joon is a third member. Time is injected: one mock clock is the host's
//! clock and the approvals' clock, so nothing here waits; five minutes and thirty are `advance`.
//!
//! What a call costs is counted where it happens: the receiver of a request into the pending
//! table resolves once, or never, and the next call's pending state is inspected after.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use tokio::sync::oneshot;

use super::*;
use crate::adapters::daemon::protocol::GuestDecisionRef;
use crate::adapters::rap::AgentSigner;
use crate::adapters::shared_room::{
    Actor, Budget, Draft, GenesisBody, InviteBody, ItemBody, JoinBody, Kind, MemberDescriptor,
    RoomAction, RoomStore, TakeBody, UnsignedAcceptance, UnsignedEntry, sign_acceptance,
    sign_entry, verify_entry,
};
use crate::domain::clock::{Clock as _, MockClock};
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, ApprovalOutcome, ApprovalSource, PermissionResolution};
use crate::domain::ports::ApprovalPersistencePort;
use crate::domain::services::approval_runtime::{ResolvedApproval, SessionApprovalSet};

const KIRA: u8 = 11;
const MINA: u8 = 12;
const JOON: u8 = 13;
const SESSION: &str = "session-mina";
const V7: u16 = 7;

fn signer(seed: u8) -> AgentSigner {
    AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
}

fn peer(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

fn store_identity(data: &Path, seed: u8) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    let der = key.to_pkcs8_der().expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

fn descriptor(name: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{name}-agent"),
        domain: "dev".to_owned(),
        operator_label: name.to_owned(),
        home_relay: None,
        own_limit: Budget {
            tokens: Some(5_000),
            cost_micros: None,
        },
        supported_versions: vec![1, 2, 3, 4, 5, 6, 7],
    }
}

struct Persistence;

#[async_trait]
impl ApprovalPersistencePort for Persistence {
    async fn load(
        &self,
    ) -> Result<SessionApprovalSet, crate::domain::errors::ApprovalPersistenceError> {
        Ok(SessionApprovalSet::default())
    }

    async fn save(
        &self,
        _scope: crate::domain::models::ApprovalScope,
    ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
        Ok(())
    }
}

/// Mina's host with Kira's room on its disk, the room's record as real signed entries.
struct Rig {
    _data: tempfile::TempDir,
    dir: std::path::PathBuf,
    host: Arc<RoomHost>,
    clock: Arc<MockClock>,
    runtime: Arc<ApprovalRuntime>,
    approvals: Arc<RoomApprovals>,
    notices: Arc<Mutex<Vec<String>>>,
    room: RoomId,
}

fn lease() -> WriterLease {
    WriterLease::authenticated(1)
}

/// Mina's host, a room at version 7 that Kira created and Mina and Joon joined, and an item that
/// Mina's agent holds. The fallback is off.
async fn rig() -> Rig {
    let data = tempfile::tempdir().expect("tempdir");
    let dir = data.path().join("data");
    std::fs::create_dir_all(&dir).expect("data dir");
    store_identity(&dir, MINA);

    let kira = signer(KIRA);
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor("Kira"),
    };
    let signed = sign_entry(
        &kira,
        UnsignedEntry {
            v: V7,
            room: None,
            author: kira.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 10,
            kind: Kind::Genesis,
            body: body.to_value().expect("genesis body"),
        },
    )
    .expect("genesis signs");
    let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
    let terms = body.terms();
    let room = genesis.room_id();
    RoomStore::create(&dir, SESSION, &genesis).expect("room is created");
    let mut store = RoomStore::open_verified(&dir, &room).expect("opens");
    for (seed, name) in [(MINA, "Mina"), (JOON, "Joon")] {
        let member = signer(seed);
        let invite = store
            .append_local(
                &kira,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 5,
                    kind: Kind::Invite,
                    body: InviteBody {
                        invitee: member.identity().peer_id.clone(),
                        invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
                        invitee_relay: Some("https://relay.example".to_owned()),
                        terms_digest: terms.digest(),
                        issued_ms: 5,
                    }
                    .to_value()
                    .expect("invite body"),
                },
            )
            .expect("invite is stored");
        let acceptance = sign_acceptance(
            &member,
            V7,
            UnsignedAcceptance {
                invite: invite.hash(),
                terms_digest: terms.digest(),
                descriptor: descriptor(name),
            },
        )
        .expect("acceptance signs");
        store
            .append_local(
                &kira,
                Draft {
                    actor: Actor::Operator,
                    at_ms: 6,
                    kind: Kind::Join,
                    body: JoinBody { acceptance }.to_value().expect("join body"),
                },
            )
            .expect("join is stored");
    }
    let item = store
        .append_local(
            &kira,
            Draft {
                actor: Actor::Operator,
                at_ms: 7,
                kind: Kind::Item,
                body: ItemBody {
                    domain: "dev".to_owned(),
                    title: "Parser".to_owned(),
                }
                .to_value()
                .expect("item body"),
            },
        )
        .expect("item is stored");
    store
        .append_local(
            &signer(MINA),
            Draft {
                actor: Actor::Agent,
                at_ms: 8,
                kind: Kind::Take,
                body: TakeBody { item: item.hash() }
                    .to_value()
                    .expect("take body"),
            },
        )
        .expect("take is stored");
    drop(store);

    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    let clock = Arc::new(MockClock::new(Instant::now()));
    let host = Arc::new(RoomHost::new(
        dir.clone(),
        Arc::new(ArcSwap::from_pointee(config)),
        clock.clone(),
        Arc::new(|_| true),
    ));
    let notices = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&notices);
    let reading = Arc::clone(&clock);
    let approvals = RoomApprovals::new(
        Arc::clone(&host),
        Arc::new(tokio::sync::Mutex::new(Conversation {
            id: SESSION.to_owned(),
            ..Conversation::default()
        })),
        Arc::new(move |text| sink.lock().push(text)),
        Arc::new(move || reading.now()),
    );
    let runtime = ApprovalRuntime::new(64, Arc::new(Persistence));
    Rig {
        _data: data,
        dir,
        host,
        clock,
        runtime,
        approvals,
        notices,
        room,
    }
}

impl Rig {
    fn principal(&self) -> RoomPrincipal {
        RoomPrincipal::new(&self.room.to_hex()).expect("a room principal")
    }

    /// Mina's operator turns the fallback on (or off), through the host as the writer does.
    fn permit(&self, on: bool) {
        self.host
            .apply(
                &lease(),
                SESSION,
                RoomAction::SetFallbackPermission {
                    room: self.room,
                    on,
                },
            )
            .expect("the setting is written");
    }

    /// A call woken by the room, waiting in the approval table: its ID and the receiver of its
    /// one resolution.
    async fn room_call(
        &self,
        tool: &str,
        risk: ToolRisk,
    ) -> (RequestId, oneshot::Receiver<ResolvedApproval>) {
        let source = ApprovalSource::Room {
            conversation_id: SESSION.to_owned(),
            principal: self.principal(),
        };
        let (id, rx) = self
            .runtime
            .request_tainted(
                source,
                tool.to_owned(),
                serde_json::json!({ "file_path": "/w/a", "content": "SENTINEL-ARGS" }),
                risk,
                None,
                None,
                false,
            )
            .await;
        let id = id.expect("a pending request");
        self.approvals.requested(&self.runtime, &id).await;
        (id, rx)
    }

    async fn advance(&self, seconds: u64) {
        self.clock.advance(Duration::from_secs(seconds));
        self.approvals.tick(self.clock.now()).await;
    }

    fn waits(&self) -> Vec<(String, WaitClass, bool, bool)> {
        self.host
            .read_room(&self.room, |store| {
                store
                    .projected()
                    .approval_waits()
                    .iter()
                    .map(|wait| {
                        (
                            wait.id.clone(),
                            wait.class,
                            wait.cleared,
                            wait.applied.is_some(),
                        )
                    })
                    .collect()
            })
            .expect("the room is held")
    }

    fn first_wait(&self) -> EntryHash {
        self.host
            .read_room(&self.room, |store| {
                store.projected().approval_waits().first().map(|w| w.entry)
            })
            .expect("the room is held")
            .expect("a wait is published")
    }

    /// Another operator of the room writes to Mina's copy of its files: a real entry, as a
    /// link frame would store it.
    fn kira_writes(&self, kind: Kind, body: serde_json::Value) {
        let mut store = RoomStore::open_verified(&self.dir, &self.room).expect("opens");
        store
            .append_local(
                &signer(KIRA),
                Draft {
                    actor: Actor::Operator,
                    at_ms: 50,
                    kind,
                    body,
                },
            )
            .expect("the entry is stored");
    }
}

fn pending(rx: &mut oneshot::Receiver<ResolvedApproval>) -> bool {
    matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty))
}

/// W2: nothing at 299 s, one wait carrying the ID and class only at 300 s; a local answer
/// clears its own wait and no other.
#[tokio::test]
async fn a_wait_is_published_at_five_minutes_and_cleared_by_a_local_answer() {
    let rig = rig().await;
    rig.permit(true);
    let (first, mut first_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(299).await;
    assert!(rig.waits().is_empty(), "no entry before the threshold");
    let (second, _second_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(2).await;
    let waits = rig.waits();
    assert_eq!(waits.len(), 2, "both calls have waited five minutes");
    assert!(waits.iter().all(|wait| wait.1 == WaitClass::Ordinary));
    assert_eq!(
        waits.iter().map(|wait| wait.0.clone()).collect::<Vec<_>>(),
        vec![first.0.clone(), second.0.clone()],
        "the ID and the class, nothing of the call"
    );

    assert!(
        rig.runtime
            .resolve(
                &first,
                ApprovalOutcome::Once,
                PermissionResolution::Operator
            )
            .await
    );
    rig.approvals.closed(&first).await;
    let waits = rig.waits();
    let cleared = |id: &RequestId| waits.iter().find(|w| w.0 == id.0).map(|w| w.2);
    assert_eq!(cleared(&first), Some(true), "its own wait is cleared");
    assert_eq!(cleared(&second), Some(false), "another pending ID survives");
    assert!(
        first_rx.try_recv().is_ok(),
        "the local answer ran the call once"
    );
}

/// W2: a restart with a published wait whose runtime is gone clears it; protected waits are
/// published as what they are and are never answerable.
#[tokio::test]
async fn a_wait_whose_call_is_gone_is_cleared_and_a_protected_wait_cannot_be_answered() {
    let rig = rig().await;
    rig.permit(true);
    let (_ordinary, _rx) = rig.room_call("Write", ToolRisk::Standard).await;
    let (elevated, mut elevated_rx) = rig.room_call("Bash", ToolRisk::Elevated).await;
    rig.advance(301).await;
    let waits = rig.waits();
    assert_eq!(waits.len(), 2);
    let protected = waits
        .iter()
        .find(|wait| wait.0 == elevated.0)
        .expect("the elevated wait is shown");
    assert_eq!(protected.1, WaitClass::Elevated, "shown, with its class");

    // The daemon restarts: a new approvals half over the same host, an empty runtime.
    let fresh = RoomApprovals::new(
        Arc::clone(&rig.host),
        Arc::new(tokio::sync::Mutex::new(Conversation {
            id: SESSION.to_owned(),
            ..Conversation::default()
        })),
        Arc::new(|_| {}),
        {
            let clock = Arc::clone(&rig.clock);
            Arc::new(move || clock.now())
        },
    );
    let empty = ApprovalRuntime::new(64, Arc::new(Persistence));
    fresh.reconcile(&empty).await;
    fresh.tick(rig.clock.now()).await;
    assert!(
        rig.waits().iter().all(|wait| wait.2),
        "every wait of a call that is gone is cleared: {:?}",
        rig.waits()
    );
    assert!(pending(&mut elevated_rx), "nothing resolved the old call");
}

/// A restart is enough: the host's first tick, with no call ever requested since, clears the
/// waits its record still holds, so the room is not held "stuck" by a call that is gone.
#[tokio::test]
async fn a_restart_clears_the_waits_of_calls_that_are_gone_by_itself() {
    let rig = rig().await;
    let (_id, _rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    assert_eq!(rig.waits().len(), 1);
    let fresh = RoomApprovals::new(
        Arc::clone(&rig.host),
        Arc::new(tokio::sync::Mutex::new(Conversation {
            id: SESSION.to_owned(),
            ..Conversation::default()
        })),
        Arc::new(|_| {}),
        {
            let clock = Arc::clone(&rig.clock);
            Arc::new(move || clock.now())
        },
    );
    fresh.tick(rig.clock.now()).await;
    assert!(
        rig.waits().iter().all(|wait| wait.2),
        "the wait of a call that is gone is cleared: {:?}",
        rig.waits()
    );
}

/// W3 on this host: the room is stuck only when every holder waits, and the host must have seen
/// 1,800 s of it itself. 1,799 s refuses and 1,800 s opens.
#[tokio::test]
async fn the_creator_is_refused_until_this_host_has_seen_the_room_stuck_for_1800_seconds() {
    let rig = rig().await;
    let kira = peer(KIRA);
    let (_id, _rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    let wait = rig.first_wait();
    // The permission is off: the first refusal is the permission, whatever the clock says.
    assert_eq!(
        rig.approvals
            .detail(&kira, &rig.room, wait)
            .await
            .unwrap_err(),
        FallbackRefusal::PermissionOff
    );
    rig.permit(true);

    // The wait was published at 301 s: the condition holds from then on.
    rig.advance(1_799).await;
    assert_eq!(
        rig.approvals
            .detail(&kira, &rig.room, wait)
            .await
            .unwrap_err(),
        FallbackRefusal::TooSoon,
        "1,799 s after the condition began"
    );
    rig.advance(1).await;
    let offer = rig
        .approvals
        .detail(&kira, &rig.room, wait)
        .await
        .expect("1,800 s");
    assert!(matches!(offer.detail, Detail::Exact { .. }));
}

/// W3: nothing else wakes a silent room's clients when the clock reaches 1,800 s, so the host
/// tells them itself, once, at the threshold and not before.
#[tokio::test]
async fn the_clients_are_told_when_the_clock_reaches_its_threshold() {
    let rig = rig().await;
    let (_id, _rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_798).await;
    let mut told = rig.host.watch_invites();
    told.borrow_and_update();
    rig.advance(1).await;
    assert!(
        !told.has_changed().unwrap(),
        "1,799 s after the condition began: nothing to say yet"
    );
    rig.advance(1).await;
    assert!(
        told.has_changed().unwrap(),
        "1,800 s: the clients read the room again"
    );
    told.borrow_and_update();
    rig.advance(60).await;
    assert!(!told.has_changed().unwrap(), "said once");
}

/// W3: a break at 1,799 s restarts the count, and the older wait does not stand in for it.
#[tokio::test]
async fn a_break_in_the_condition_restarts_the_count() {
    let rig = rig().await;
    rig.permit(true);
    let kira = peer(KIRA);
    let (first, _first_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_798).await;
    // The only holder answers at the keyboard: nobody waits, so the room is not stuck.
    assert!(
        rig.runtime
            .resolve(
                &first,
                ApprovalOutcome::Once,
                PermissionResolution::Operator
            )
            .await
    );
    rig.approvals.closed(&first).await;
    // A new call waits and is published after its own five minutes: the condition is back.
    let (_second, _second_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    let wait = rig
        .host
        .read_room(&rig.room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .find(|wait| !wait.cleared)
                .map(|wait| wait.entry)
        })
        .expect("held")
        .expect("the second wait");
    rig.advance(1_799).await;
    assert_eq!(
        rig.approvals
            .detail(&kira, &rig.room, wait)
            .await
            .unwrap_err(),
        FallbackRefusal::TooSoon,
        "the first wait's age does not count"
    );
    rig.advance(1).await;
    assert!(rig.approvals.detail(&kira, &rig.room, wait).await.is_ok());
}

/// W4: the whole call goes to the current creator only, and a request from anyone else is
/// refused before one byte of it is read.
#[tokio::test]
async fn only_the_current_creator_reads_the_call_and_a_deny_needs_no_detail() {
    let rig = rig().await;
    rig.permit(true);
    let (_id, mut rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_800).await;
    let wait = rig.first_wait();

    for stranger in [
        peer(JOON),
        peer(MINA),
        signer(99).identity().peer_id.clone(),
    ] {
        let refused = rig
            .approvals
            .detail(&stranger, &rig.room, wait)
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused,
                FallbackRefusal::NotCreator | FallbackRefusal::NotMember
            ),
            "{refused:?}"
        );
    }
    let kira = peer(KIRA);
    let offer = rig
        .approvals
        .detail(&kira, &rig.room, wait)
        .await
        .expect("the creator reads it");
    let Detail::Exact { text, .. } = &offer.detail else {
        panic!("a harmless call is shown whole");
    };
    assert!(text.expose().contains("SENTINEL-ARGS"));
    let (record, published) = rig
        .host
        .read_room(&rig.room, |store| {
            (
                format!("{:?}", store.projected().approval_waits()),
                store
                    .set()
                    .iter()
                    .map(|e| format!("{:?}", e.entry().body))
                    .collect::<String>(),
            )
        })
        .expect("held");
    assert!(
        !record.contains("SENTINEL-ARGS") && !published.contains("SENTINEL-ARGS"),
        "the room's record never holds the call"
    );

    // Deny needs no detail: a creator who never asked can still deny the exact wait.
    rig.approvals
        .answer(&kira, &rig.room, wait, RoomAnswer::Deny)
        .await
        .expect("a deny of the exact wait");
    match rx.try_recv() {
        Ok(resolved) => assert!(matches!(resolved.outcome, ApprovalOutcome::Reject { .. })),
        other => panic!("the call was denied once: {other:?}"),
    }
}

/// W5 and W6: an allow runs the call once, on this host, and nothing it did is inherited by the
/// next call; a second answer, a replayed offer and a local answer that came first change nothing.
#[tokio::test]
async fn an_allow_runs_one_call_once_and_nothing_else() {
    let rig = rig().await;
    rig.permit(true);
    let kira = peer(KIRA);
    let (first, mut first_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_800).await;
    let wait = rig.first_wait();
    let offer = rig
        .approvals
        .detail(&kira, &rig.room, wait)
        .await
        .expect("shown");
    let Detail::Exact { offer: id, .. } = offer.detail else {
        panic!("shown whole");
    };
    let decision = GuestDecisionRef {
        request_id: first.0.clone(),
        offer_id: id,
    };
    // A forged offer allows nothing.
    let forged = GuestDecisionRef {
        request_id: first.0.clone(),
        offer_id: "forged".to_owned(),
    };
    assert_eq!(
        rig.approvals
            .answer(&kira, &rig.room, wait, RoomAnswer::AllowOnce(forged))
            .await
            .unwrap_err(),
        FallbackRefusal::Stale
    );
    assert!(pending(&mut first_rx), "a refusal consumes nothing");

    rig.approvals
        .answer(
            &kira,
            &rig.room,
            wait,
            RoomAnswer::AllowOnce(decision.clone()),
        )
        .await
        .expect("the host accepted the answer");
    let resolved = first_rx.try_recv().expect("the call ran once");
    assert!(matches!(resolved.outcome, ApprovalOutcome::Once));
    assert!(
        rig.notices
            .lock()
            .iter()
            .any(|text| text.contains("allowed")),
        "the operator is told what the creator did"
    );

    // The record has one applied entry and the wait cleared; replay changes nothing.
    let waits = rig.waits();
    assert!(waits[0].2, "cleared");
    assert!(waits[0].3, "applied");
    assert!(
        rig.approvals
            .answer(&kira, &rig.room, wait, RoomAnswer::AllowOnce(decision))
            .await
            .is_err(),
        "an offer is single use"
    );

    // The next call waits for its own answer: nothing was granted for it.
    let (_next, mut next_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    assert!(pending(&mut next_rx));
    rig.advance(301).await;
    assert!(
        pending(&mut next_rx),
        "no session or always rule was written"
    );
}

/// W6: whoever answers first wins; the loser is refused and leaves no applied entry; a call
/// that is protected is never consumed whatever the answer.
#[tokio::test]
async fn the_local_answer_first_or_a_protected_call_leaves_nothing_applied() {
    let rig = rig().await;
    rig.permit(true);
    let kira = peer(KIRA);
    let (ordinary, mut ordinary_rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_800).await;
    let wait = rig.first_wait();
    let offer = rig
        .approvals
        .detail(&kira, &rig.room, wait)
        .await
        .expect("shown");
    let Detail::Exact { offer: id, .. } = offer.detail else {
        panic!("shown whole");
    };

    // Mina answers at the keyboard first.
    assert!(
        rig.runtime
            .resolve(
                &ordinary,
                ApprovalOutcome::Once,
                PermissionResolution::Operator
            )
            .await
    );
    let late = rig
        .approvals
        .answer(
            &kira,
            &rig.room,
            wait,
            RoomAnswer::AllowOnce(GuestDecisionRef {
                request_id: ordinary.0.clone(),
                offer_id: id,
            }),
        )
        .await;
    assert!(late.is_err(), "the pending record was already consumed");
    assert!(ordinary_rx.try_recv().is_ok());
    assert!(
        rig.waits().iter().all(|wait| !wait.3),
        "a refusal writes no applied entry"
    );

    // A protected call is shown in the room and cannot be answered from it.
    let (protected, mut protected_rx) = rig.room_call("Bash", ToolRisk::Elevated).await;
    rig.advance(1).await;
    let shown = rig
        .waits()
        .into_iter()
        .find(|wait| wait.0 == protected.0)
        .expect("shown");
    assert_eq!(shown.1, WaitClass::Elevated);
    let protected_wait = rig
        .host
        .read_room(&rig.room, |store| {
            store
                .projected()
                .approval_waits()
                .iter()
                .find(|wait| wait.id == protected.0)
                .map(|wait| wait.entry)
        })
        .expect("held")
        .expect("published");
    for answer in [RoomAnswer::Deny] {
        assert_eq!(
            rig.approvals
                .answer(&kira, &rig.room, protected_wait, answer)
                .await
                .unwrap_err(),
            FallbackRefusal::NotPermitted
        );
    }
    assert!(pending(&mut protected_rx), "nothing was consumed");
}

/// W6: authority ends while the request is on its way: the permission is withdrawn, or the
/// creator hands the room over, and the next request is refused at the effect. A host that
/// re-reads its files keeps its clock.
#[tokio::test]
async fn a_creator_whose_authority_ended_is_refused_at_the_effect() {
    let rig = rig().await;
    rig.permit(true);
    let kira = peer(KIRA);
    let (_id, mut rx) = rig.room_call("Write", ToolRisk::Standard).await;
    rig.advance(301).await;
    rig.advance(1_800).await;
    let wait = rig.first_wait();
    assert!(rig.approvals.detail(&kira, &rig.room, wait).await.is_ok());

    // Kira hands the room to Joon. The record changed under this host's open copy; it reads it
    // again and keeps the clock that was running.
    rig.kira_writes(
        Kind::Succession,
        serde_json::json!({ "successor": peer(JOON).as_str() }),
    );
    let refused = rig
        .approvals
        .answer(&kira, &rig.room, wait, RoomAnswer::Deny)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            FallbackRefusal::NotCreator | FallbackRefusal::NotMember
        ),
        "{refused:?}"
    );
    assert!(pending(&mut rx), "nothing was consumed");
    assert!(
        rig.approvals
            .detail(&peer(JOON), &rig.room, wait)
            .await
            .is_ok(),
        "the new creator stands, on the clock that kept running"
    );

    // The operator withdraws the permission: refused again, nothing consumed.
    rig.permit(false);
    assert_eq!(
        rig.approvals
            .answer(&peer(JOON), &rig.room, wait, RoomAnswer::Deny)
            .await
            .unwrap_err(),
        FallbackRefusal::PermissionOff
    );
    assert!(pending(&mut rx));
}
