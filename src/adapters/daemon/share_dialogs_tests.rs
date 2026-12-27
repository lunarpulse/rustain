//! Story 26.4, S4a: the dialogs a control link with the dialogs option is offered and decides,
//! through the issuer's door, the offer table and a real approval runtime; the other links are
//! told counts only. The holders are recording doors on the fake wire; the runtime, the
//! issuer, the feed, the lane and the writer lease are the production ones.

use super::*;
use crate::adapters::daemon::server::guest_dialogs::{GuestDialogs, GuestQuestion};
use crate::adapters::share::offers::MAX_OPEN_PER_LINK;
use crate::adapters::share::{CountsBody, OfferKind, WithdrawBody};
use crate::domain::events::QuestionChoice;
use crate::domain::models::tool_call::{ApprovalSource, RequestId};
use crate::domain::models::{ApprovalOutcome, PermissionResolution, ToolRisk};
use crate::domain::ports::ApprovalPersistencePort;
use crate::domain::services::approval_runtime::{ApprovalRuntime, ResolvedApproval};

const INPUT: &str = "SENTINEL-EXACT-CALL-4c1e";
const HOLDER: u8 = 8;
const PLAIN: u8 = 7;
const VIEWER: u8 = 6;

struct NoGrants;

#[async_trait]
impl ApprovalPersistencePort for NoGrants {
    async fn load(
        &self,
    ) -> Result<
        crate::domain::services::approval_runtime::SessionApprovalSet,
        crate::domain::errors::ApprovalPersistenceError,
    > {
        Ok(crate::domain::services::approval_runtime::SessionApprovalSet::default())
    }
    async fn save(
        &self,
        _: crate::domain::models::ApprovalScope,
    ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
        Ok(())
    }
}

/// A holder's door: it takes every frame and keeps what the issuer sent it.
struct Holder {
    seen: Mutex<Vec<ShareOp>>,
}

#[async_trait]
impl ShareDoor for Holder {
    async fn enabled(&self) -> bool {
        true
    }
    async fn handle(&self, _: &PeerId, frame: ShareFrame) -> ShareReply {
        self.seen.lock().push(frame.op);
        ShareReply::Accepted
    }
}

struct Fixture {
    srv: Rig,
    runtime: Arc<ApprovalRuntime>,
    doors: HashMap<u8, Arc<Holder>>,
    /// The three links: the dialogs holder, a control link without the option, a view link.
    links: HashMap<u8, (Minted, HolderProof)>,
}

async fn dialogs() -> Fixture {
    let net = Arc::new(Net::default());
    let srv = rig_on(&net, 9, &[HOLDER, PLAIN, VIEWER], control());
    let mut doors = HashMap::new();
    let mut links = HashMap::new();
    for (seed, role, dialogs) in [
        (HOLDER, Role::Control, true),
        (PLAIN, Role::Control, false),
        (VIEWER, Role::View, false),
    ] {
        let door = Arc::new(Holder {
            seen: Mutex::new(Vec::new()),
        });
        net.doors
            .lock()
            .insert(peer(seed), door.clone() as Arc<dyn ShareDoor>);
        doors.insert(seed, door);
        srv.inner().world.refresh(&[peer(seed)]);
        let now = srv.inner().clock.now();
        let minted = srv
            .inner()
            .issuer
            .lock()
            .mint(
                MintRequest {
                    role,
                    options: GrantOptions { dialogs },
                    audience: peer(seed),
                    lease_generation: WRITER,
                },
                now,
            )
            .expect("minted");
        let proof = HolderProof::random();
        assert!(matches!(
            srv.claim(&peer(seed), &minted, &proof).await,
            ShareReply::Granted(_)
        ));
        links.insert(seed, (minted, proof));
    }
    Fixture {
        srv,
        runtime: ApprovalRuntime::new(64, Arc::new(NoGrants)),
        doors,
        links,
    }
}

impl Fixture {
    /// Raise an approval and tell the host, as the daemon's gate does.
    async fn raise(
        &self,
        source: ApprovalSource,
        tool: &str,
        risk: ToolRisk,
    ) -> (RequestId, tokio::sync::oneshot::Receiver<ResolvedApproval>) {
        let (id, rx) = self
            .runtime
            .request(
                source,
                tool.into(),
                serde_json::json!({ "command": INPUT }),
                risk,
                None,
                None,
            )
            .await;
        let id = id.unwrap();
        GuestDialogs::requested(self.srv.host.as_ref(), &self.runtime, &id).await;
        (id, rx)
    }

    /// Everything the holder `seed` was sent so far, once at least `at_least` frames of the
    /// kind `want` have arrived (or a short wait has passed).
    async fn sent(&self, seed: u8, want: fn(&ShareOp) -> bool, at_least: usize) -> Vec<ShareOp> {
        for _ in 0..100 {
            let seen = self.doors[&seed].seen.lock().clone();
            if seen.iter().filter(|op| want(op)).count() >= at_least {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        self.doors[&seed].seen.lock().clone()
    }

    fn decide_op(&self, seed: u8, request: &str, offer: &str, decision: Decision) -> ShareOp {
        let (minted, proof) = &self.links[&seed];
        ShareOp::Decide(DecideBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
            request: request.to_owned(),
            offer: offer.to_owned(),
            decision,
        })
    }

    async fn decide(&self, seed: u8, request: &str, offer: &str, decision: Decision) -> ShareReply {
        let op = self.decide_op(seed, request, offer, decision);
        self.srv.handle(&peer(seed), op).await
    }
}

fn is_offer(op: &ShareOp) -> bool {
    matches!(op, ShareOp::Offer(_))
}

fn is_counts(op: &ShareOp) -> bool {
    matches!(op, ShareOp::Counts(_))
}

fn is_withdraw(op: &ShareOp) -> bool {
    matches!(op, ShareOp::Withdraw(_))
}

fn offers(seen: &[ShareOp]) -> Vec<crate::adapters::share::OfferBody> {
    seen.iter()
        .filter_map(|op| match op {
            ShareOp::Offer(body) => Some(body.clone()),
            _ => None,
        })
        .collect()
}

fn last_counts(seen: &[ShareOp]) -> Option<(u16, u16, u16)> {
    seen.iter().rev().find_map(|op| match op {
        ShareOp::Counts(CountsBody {
            ordinary,
            elevated,
            consent,
            ..
        }) => Some((*ordinary, *elevated, *consent)),
        _ => None,
    })
}

fn own_turn() -> ApprovalSource {
    ApprovalSource::ForegroundTurn {
        conversation_id: "conv".into(),
    }
}

fn consent_source() -> ApprovalSource {
    ApprovalSource::RemotePeer {
        conversation_id: "conv".into(),
        peer_id: peer(3),
        principal: None,
    }
}

fn wire_text(seen: &[ShareOp]) -> String {
    seen.iter()
        .map(|op| serde_json::to_string(op).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_dialogs_link_is_offered_the_exact_call_and_every_link_is_told_the_count() {
    let rig = dialogs().await;
    let (id, _rx) = rig.raise(own_turn(), "Bash", ToolRisk::Standard).await;

    let holder = rig.sent(HOLDER, is_offer, 1).await;
    let offered = offers(&holder);
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].request, id.0);
    assert_eq!(offered[0].kind, OfferKind::Tool);
    assert!(offered[0].choices.is_empty());
    assert!(offered[0].text.expose().contains(INPUT), "the exact call");
    assert!(offered[0].text.expose().starts_with("Bash\n"));
    assert_eq!(offered[0].link, rig.links[&HOLDER].0.id);

    for other in [PLAIN, VIEWER] {
        let seen = rig.sent(other, is_counts, 1).await;
        assert!(offers(&seen).is_empty(), "no offer to {other}");
        assert!(
            !wire_text(&seen).contains(INPUT),
            "the call never crossed to {other}"
        );
        assert_eq!(
            last_counts(&seen),
            Some((1, 0, 0)),
            "the count reaches {other}"
        );
    }
    assert_eq!(last_counts(&holder), Some((1, 0, 0)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elevated_and_consent_calls_are_counts_only_whatever_the_options() {
    let rig = dialogs().await;
    let (_bash, _a) = rig.raise(own_turn(), "Bash", ToolRisk::Elevated).await;
    let (_blocked, _b) = rig.raise(own_turn(), "Bash", ToolRisk::Blocked).await;
    let (_consent, _c) = rig
        .raise(consent_source(), "a2a/sender-consent", ToolRisk::Standard)
        .await;

    for seed in [HOLDER, PLAIN, VIEWER] {
        let seen = rig.sent(seed, is_counts, 3).await;
        assert!(offers(&seen).is_empty(), "nothing is offered to {seed}");
        assert!(!wire_text(&seen).contains(INPUT));
        assert_eq!(last_counts(&seen), Some((0, 2, 1)), "{seed}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_once_runs_the_call_once_and_a_repeat_changes_nothing() {
    let rig = dialogs().await;
    let (id, rx) = rig.raise(own_turn(), "Write", ToolRisk::Standard).await;
    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);

    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        ShareReply::Accepted
    );
    let resolved = rx.await.unwrap();
    assert!(matches!(resolved.outcome, ApprovalOutcome::Once));
    assert_eq!(resolved.resolution, PermissionResolution::Policy);
    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::Stale),
        "the same answer again finds nothing"
    );
    assert!(
        rig.runtime.snapshot_session().await.always_tools.is_empty(),
        "no standing grant"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deny_rejects_the_call() {
    let rig = dialogs().await;
    let (id, rx) = rig.raise(own_turn(), "Write", ToolRisk::Standard).await;
    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);
    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::Deny)
            .await,
        ShareReply::Accepted
    );
    assert!(matches!(
        rx.await.unwrap().outcome,
        ApprovalOutcome::Reject { feedback: None }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_after_the_local_writer_answered_changes_nothing_and_says_so() {
    let rig = dialogs().await;
    let (id, rx) = rig.raise(own_turn(), "Write", ToolRisk::Standard).await;
    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);

    // The writer answers first, and the daemon tells the host the dialog is over.
    assert!(
        rig.runtime
            .resolve(
                &id,
                ApprovalOutcome::Reject { feedback: None },
                PermissionResolution::Operator
            )
            .await
    );
    GuestDialogs::closed(rig.srv.host.as_ref(), &id).await;
    assert!(matches!(
        rx.await.unwrap().outcome,
        ApprovalOutcome::Reject { .. }
    ));

    let withdrawn = rig.sent(HOLDER, is_withdraw, 1).await;
    assert!(withdrawn.iter().any(|op| matches!(
        op,
        ShareOp::Withdraw(WithdrawBody { request, offer: closed, .. })
            if *request == id.0 && *closed == offer.offer
    )));
    assert_eq!(
        last_counts(&withdrawn),
        Some((0, 0, 0)),
        "and the count falls"
    );
    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::Stale)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_offer_request_shape_or_holder_decides_nothing_and_the_offer_stands() {
    let rig = dialogs().await;
    let (id, rx) = rig.raise(own_turn(), "Write", ToolRisk::Standard).await;
    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);

    assert_eq!(
        rig.decide(HOLDER, &id.0, "someone-elses", Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::Stale)
    );
    assert_eq!(
        rig.decide(HOLDER, "another-request", &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::Stale)
    );
    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::Choose("a".into()))
            .await,
        refusal(ShareRefusal::NotPermitted),
        "a call takes allow or deny only"
    );
    // The other links hold no offer and may decide nothing, with this offer's own ids.
    assert_eq!(
        rig.decide(PLAIN, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::NotPermitted)
    );
    assert_eq!(
        rig.decide(VIEWER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::NotPermitted)
    );
    // A host that is not the link's holder is told so, and the offer is not its to take.
    let op = rig.decide_op(HOLDER, &id.0, &offer.offer, Decision::AllowOnce);
    assert_eq!(
        rig.srv.handle(&peer(PLAIN), op).await,
        refusal(ShareRefusal::NotAudience)
    );
    // Nothing was decided; the control: the right answer still works.
    assert!(rig.runtime.guest_view(&id).await.is_some());
    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        ShareReply::Accepted
    );
    assert!(matches!(rx.await.unwrap().outcome, ApprovalOutcome::Once));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_grant_decides_nothing_and_leaves_the_call_to_the_local_writer() {
    let rig = dialogs().await;
    let (id, _rx) = rig.raise(own_turn(), "Write", ToolRisk::Standard).await;
    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);

    let ended = rig
        .srv
        .inner()
        .issuer
        .lock()
        .revoke(&rig.links[&HOLDER].0.id)
        .into_iter()
        .collect::<Vec<_>>();
    rig.srv.inner().ended(&ended);

    assert_eq!(
        rig.decide(HOLDER, &id.0, &offer.offer, Decision::AllowOnce)
            .await,
        refusal(ShareRefusal::Expired)
    );
    assert!(
        rig.runtime.guest_view(&id).await.is_some(),
        "the call is still pending"
    );
    assert!(
        rig.runtime
            .resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await,
        "the local writer still decides it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_holder_has_a_bound_on_open_offers_and_the_rest_are_counts() {
    let rig = dialogs().await;
    let mut keep = Vec::new();
    for _ in 0..(MAX_OPEN_PER_LINK + 3) {
        keep.push(rig.raise(own_turn(), "Write", ToolRisk::Standard).await);
    }
    let seen = rig.sent(HOLDER, is_offer, MAX_OPEN_PER_LINK).await;
    assert_eq!(offers(&seen).len(), MAX_OPEN_PER_LINK);
    assert_eq!(
        last_counts(&seen).map(|counts| counts.0),
        Some(u16::try_from(MAX_OPEN_PER_LINK + 3).unwrap())
    );
}

fn question(
    tool_use_id: &str,
    choices: Vec<QuestionChoice>,
) -> (GuestQuestion, tokio::sync::oneshot::Receiver<String>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    (
        GuestQuestion {
            tool_use_id: tool_use_id.into(),
            question: "Which one?".into(),
            choices,
            answer: tx,
        },
        rx,
    )
}

fn two_choices() -> Vec<QuestionChoice> {
    vec![
        QuestionChoice {
            id: "a".into(),
            label: "Alpha".into(),
        },
        QuestionChoice {
            id: "b".into(),
            label: "Beta".into(),
        },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finite_question_is_answered_by_an_offered_id_only_and_by_its_label() {
    let rig = dialogs().await;
    let (asked, mut rx) = question("toolu_secret_provider_id", two_choices());
    GuestDialogs::question(rig.srv.host.as_ref(), asked).await;

    let offer = offers(&rig.sent(HOLDER, is_offer, 1).await).remove(0);
    assert_eq!(offer.kind, OfferKind::Question);
    assert_eq!(offer.choices.len(), 2);
    assert_eq!(offer.text.expose(), "Which one?");
    assert!(
        !offer.request.contains("toolu_secret_provider_id"),
        "the model's call id is not sent"
    );
    for other in [PLAIN, VIEWER] {
        assert!(offers(&rig.sent(other, |_| false, 0).await).is_empty());
    }

    for wrong in [
        Decision::Choose("c".into()),
        Decision::Choose("A".into()),
        Decision::AllowOnce,
        Decision::Deny,
    ] {
        assert_eq!(
            rig.decide(HOLDER, &offer.request, &offer.offer, wrong)
                .await,
            refusal(ShareRefusal::NotPermitted)
        );
    }
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(
        rig.decide(
            HOLDER,
            &offer.request,
            &offer.offer,
            Decision::Choose("b".into())
        )
        .await,
        ShareReply::Accepted
    );
    assert_eq!(rx.await.unwrap(), "Beta");
    assert_eq!(
        rig.decide(
            HOLDER,
            &offer.request,
            &offer.offer,
            Decision::Choose("a".into())
        )
        .await,
        refusal(ShareRefusal::Stale),
        "answered once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_nobody_can_answer_is_dropped_so_its_turn_ends_as_it_always_did() {
    let rig = dialogs().await;
    // No choices: the free-text question every local card shows. Not offered.
    let (free, free_rx) = question("t1", Vec::new());
    GuestDialogs::question(rig.srv.host.as_ref(), free).await;
    assert!(free_rx.await.is_err());
    assert!(offers(&rig.sent(HOLDER, |_| false, 0).await).is_empty());

    // Offered, then the only dialogs link ends: dropped.
    let (asked, rx) = question("t2", two_choices());
    GuestDialogs::question(rig.srv.host.as_ref(), asked).await;
    let _ = rig.sent(HOLDER, is_offer, 1).await;
    let ended = rig
        .srv
        .inner()
        .issuer
        .lock()
        .revoke(&rig.links[&HOLDER].0.id)
        .into_iter()
        .collect::<Vec<_>>();
    rig.srv.inner().ended(&ended);
    assert!(rx.await.is_err(), "the answer channel closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_dialogs_link_nothing_is_offered_and_a_question_is_dropped() {
    let net = Arc::new(Net::default());
    let srv = rig_on(&net, 9, &[PLAIN], control());
    let (asked, rx) = question("t", two_choices());
    GuestDialogs::question(srv.host.as_ref(), asked).await;
    assert!(rx.await.is_err());
    let runtime = ApprovalRuntime::new(8, Arc::new(NoGrants));
    let (id, _rx) = runtime
        .request(
            own_turn(),
            "Write".into(),
            serde_json::json!({}),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    GuestDialogs::requested(srv.host.as_ref(), &runtime, &id.unwrap()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(net.sent.lock().is_empty(), "no frame went anywhere");
}

// ── Two daemons: the reader on one decides a dialog of the other ────────────────────────────

use crate::adapters::daemon::protocol::{GuestDecisionRef, ReaderAct, ReaderEvent};

/// Two hosts, srv's link for hq made with the dialogs option and opened by hq's writer.
async fn watching_with_dialogs() -> (Pair, Arc<ApprovalRuntime>) {
    let mut pair = pair_with(control()).await;
    let minted = {
        let srv = &pair.srv;
        srv.inner()
            .world
            .refresh(std::slice::from_ref(&pair.hq.local));
        let now = srv.inner().clock.now();
        srv.inner()
            .issuer
            .lock()
            .mint(
                MintRequest {
                    role: Role::Control,
                    options: GrantOptions { dialogs: true },
                    audience: pair.hq.local.clone(),
                    lease_generation: WRITER,
                },
                now,
            )
            .expect("minted")
    };
    let link = LinkText::new(&minted.link);
    assert_eq!(pair.hq.host.open(&link, WRITER).await, ShareOutcome::Done);
    let seen = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Live)))
        .await;
    assert!(
        seen.iter().any(|event| matches!(
            event,
            ReaderEvent::Granted {
                role: Role::Control,
                dialogs: true
            }
        )),
        "the reader is told it may decide: {seen:?}"
    );
    (pair, ApprovalRuntime::new(64, Arc::new(NoGrants)))
}

async fn raise_on(
    pair: &Pair,
    runtime: &Arc<ApprovalRuntime>,
) -> (RequestId, tokio::sync::oneshot::Receiver<ResolvedApproval>) {
    let (id, rx) = runtime
        .request(
            own_turn(),
            "Write".into(),
            serde_json::json!({ "command": INPUT }),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    let id = id.unwrap();
    GuestDialogs::requested(pair.srv.host.as_ref(), runtime, &id).await;
    (id, rx)
}

async fn offer_shown(pair: &mut Pair) -> GuestDecisionRef {
    let events = pair
        .until(|event| matches!(event, ReaderEvent::Offer(_)))
        .await;
    match events.last() {
        Some(ReaderEvent::Offer(offer)) => offer.decision.clone(),
        other => panic!("an offer: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_allows_once_and_is_told_only_after_srv_acted() {
    let (mut pair, runtime) = watching_with_dialogs().await;
    let (_id, rx) = raise_on(&pair, &runtime).await;
    let decision = offer_shown(&mut pair).await;

    assert_eq!(
        pair.hq
            .host
            .decide(decision.clone(), Decision::AllowOnce, WRITER)
            .await,
        ShareOutcome::Done
    );
    let events = pair
        .until(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
        .await;
    assert!(events.contains(&ReaderEvent::Decided {
        decision: decision.clone(),
        outcome: Decision::AllowOnce,
    }));
    assert!(matches!(rx.await.unwrap().outcome, ApprovalOutcome::Once));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deny_rejects_and_a_decision_after_the_local_writer_is_refused_in_words() {
    let (mut pair, runtime) = watching_with_dialogs().await;
    let (id, rx) = raise_on(&pair, &runtime).await;
    let decision = offer_shown(&mut pair).await;
    pair.hq
        .host
        .decide(decision.clone(), Decision::Deny, WRITER)
        .await;
    pair.until(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
        .await;
    assert!(matches!(
        rx.await.unwrap().outcome,
        ApprovalOutcome::Reject { .. }
    ));
    let _ = id;

    // A second dialog the local writer answers first: the reader's late answer changes
    // nothing, says so, and is never shown as done.
    let (id, rx) = raise_on(&pair, &runtime).await;
    let decision = offer_shown(&mut pair).await;
    assert!(
        runtime
            .resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await
    );
    pair.srv.inner().dialog_closed(&id).await;
    let closed = pair
        .until(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
        .await;
    assert!(rx.await.is_ok());
    assert!(
        !closed
            .iter()
            .any(|event| matches!(event, ReaderEvent::Decided { .. })),
        "withdrawn is not decided"
    );
    pair.hq
        .host
        .decide(decision, Decision::AllowOnce, WRITER)
        .await;
    let events = pair
        .until(|event| matches!(event, ReaderEvent::NotDone { .. }))
        .await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ReaderEvent::Decided { .. })),
        "a refused answer is never told as decided: {events:?}"
    );
    let Some(ReaderEvent::NotDone { act, reason }) = events.last() else {
        panic!("a refusal: {events:?}");
    };
    assert_eq!(*act, ReaderAct::Decide);
    assert!(
        reason.contains("no longer open") || reason.contains("already decided"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_the_link_closes_the_card_and_leaves_the_call_to_the_local_writer() {
    let (mut pair, runtime) = watching_with_dialogs().await;
    let (id, _rx) = raise_on(&pair, &runtime).await;
    offer_shown(&mut pair).await;
    let link = pair
        .srv
        .inner()
        .issuer
        .lock()
        .list(pair.srv.inner().clock.now())[0]
        .link;
    let ended = pair
        .srv
        .inner()
        .issuer
        .lock()
        .revoke(&link)
        .into_iter()
        .collect::<Vec<_>>();
    pair.srv.inner().ended(&ended);
    let events = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. })))
        .await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
    );
    assert!(
        runtime.guest_view(&id).await.is_some(),
        "still pending for the local writer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finite_question_is_answered_by_choice_and_the_turn_gets_the_label() {
    let (mut pair, _runtime) = watching_with_dialogs().await;
    let (asked, rx) = question("t-1", two_choices());
    GuestDialogs::question(pair.srv.host.as_ref(), asked).await;
    let decision = offer_shown(&mut pair).await;
    pair.hq
        .host
        .decide(decision.clone(), Decision::Choose("a".into()), WRITER)
        .await;
    let events = pair
        .until(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
        .await;
    assert!(events.contains(&ReaderEvent::Decided {
        decision,
        outcome: Decision::Choose("a".into()),
    }));
    assert_eq!(rx.await.unwrap(), "Alpha");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_srv_refuses_is_never_told_to_the_reader_as_decided() {
    let (mut pair, runtime) = watching_with_dialogs().await;
    let (id, _rx) = raise_on(&pair, &runtime).await;
    let decision = offer_shown(&mut pair).await;
    // The local writer answers while hq's card is still open: srv learns of it only from hq's
    // own late answer.
    assert!(
        runtime
            .resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await
    );
    pair.hq
        .host
        .decide(decision, Decision::AllowOnce, WRITER)
        .await;
    let events = pair
        .until(|event| matches!(event, ReaderEvent::OfferClosed { .. }))
        .await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            ReaderEvent::NotDone {
                act: ReaderAct::Decide,
                ..
            }
        )),
        "the refusal reaches the reader: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ReaderEvent::Decided { .. })),
        "a refused answer is never told as decided: {events:?}"
    );
}
