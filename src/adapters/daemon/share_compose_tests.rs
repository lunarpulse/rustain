//! Story 26.4: the daemon's host of guest links, through the issuer, the door a paired
//! holder's frames reach, the control the writer's surface reaches, and (with two hosts on a
//! fake wire) a reader that opens a link on the other and watches its session.
//!
//! The pairing authority, the switch, the roles and the wire are test fakes; the issuer, the
//! holder, the feed, the writer lease, the receiver and the session replacement are the
//! production ones.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::*;
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::monotonic_ms;
use crate::adapters::daemon::protocol::{AttachMode, ConnectionTier};
use crate::adapters::daemon::protocol::{DaemonFrame, ReaderAct, ReaderState};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::rap::{Observation, Observed};
use crate::adapters::share::door::read_share;
use crate::adapters::share::issuer::Minted;
use crate::adapters::share::say::{SayPort, Sent};
use crate::adapters::share::wire::{ChunkBody, ChunkData};
use crate::adapters::share::{
    ClaimBody, DecideBody, Decision, EndBody, GrantFacts, HolderProof, PullBody, ResumeBody,
    RevokeBody, ShareRefusal, StopBody,
};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    AttemptId, DeliveryReceipt, HeldReason, LocalPrincipal, ThreadId,
};
use crate::domain::models::{
    AppConfig, ChatMessage, FrameVerdict, MessageRole, PathObservation, PortDimension, StreamChunk,
};
use crate::domain::ports::conversation_delivery::QualifiedGrant;
use crate::domain::ports::{PeerAddress, PeerTransportError};
use crate::domain::services::conversation_mailbox::Startup;
use crate::infrastructure::runtime::event_bus::RawEventKind;
use arc_swap::ArcSwap;
use tokio_util::sync::CancellationToken;

const WRITER: u64 = 1;
const HISTORY: &str = "HISTORY-PROSE-positive-control";
const LIVE: &str = "LIVE-SENTINEL-one";
const AGAIN: &str = "LIVE-SENTINEL-two";

/// The identity of the host whose signing key is `n` repeated.
fn peer(n: u8) -> PeerId {
    crate::adapters::rap::AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(
        &[n; 32],
    ))
    .identity()
    .peer_id
    .clone()
}

/// The hosts in `0` are paired with this one.
struct Paired(Vec<PeerId>);

impl GrantAuthority for Paired {
    fn qualified(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        self.0.contains(peer).then(|| QualifiedGrant {
            alias: format!("host-{}", &peer.as_str()[..4]),
            generation: 1,
            grant: GrantId::parse(format!("g-{}", &peer.as_str()[..8])).unwrap(),
        })
    }
}

struct Switch(AtomicBool);

impl ShareSwitch for Switch {
    fn enabled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set(&self, on: bool, _: &WriterLease) -> Result<(), String> {
        self.0.store(on, Ordering::SeqCst);
        Ok(())
    }
}

/// The wire between hosts: a frame to a peer is read as its door would read it and handed to
/// that peer's door, whose answer is the frame's answer.
#[derive(Default)]
struct Net {
    doors: Mutex<HashMap<PeerId, Arc<dyn ShareDoor>>>,
    /// Frames sent to this host fail, as a partition one way would.
    cut_to: Mutex<Option<PeerId>>,
    /// Every frame handed to a door, with the host it was for.
    sent: Mutex<Vec<(PeerId, ShareOp)>>,
}

struct Wire {
    net: Arc<Net>,
    me: PeerId,
}

#[async_trait]
impl PeerTransport for Wire {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        PeerAddress::from_bytes(vec![1])
    }

    async fn dial(&self, _: &PeerId) -> Result<(), PeerTransportError> {
        Ok(())
    }

    async fn send_to(
        &self,
        to: &PeerId,
        envelope: crate::domain::models::AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        if self.net.cut_to.lock().as_ref() == Some(to) {
            return Err(PeerTransportError::Closed);
        }
        let door = self.net.doors.lock().get(to).cloned();
        let (Some(door), Ok(frame)) = (door, read_share(&envelope, to)) else {
            return Err(PeerTransportError::Closed);
        };
        self.net.sent.lock().push((to.clone(), frame.op.clone()));
        let reply = door.handle(&self.me, frame).await;
        Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(reply.token()))
    }

    fn inbound(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>, PeerTransportError>
    {
        Err(PeerTransportError::InboundUnavailable)
    }

    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        Ok(())
    }
}

struct Rig {
    server: Arc<AttachServer>,
    host: Arc<ShareHost>,
    switch: Arc<Switch>,
    local: PeerId,
    _dir: tempfile::TempDir,
}

fn rig_on(net: &Arc<Net>, seed: u8, paired: &[u8], roles: RoleSet) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        Arc::new(NoOpMemory),
        Arc::new(NoOpStorage),
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(|| {
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a share test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = AttachServer::new(
        core,
        Arc::new(tokio::sync::Mutex::new(
            crate::domain::models::Conversation::default(),
        )),
        domain_tx,
    );
    let authority = Arc::new(Paired(paired.iter().map(|n| peer(*n)).collect()));
    server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            authority.clone(),
        )
    });
    server.hold_writer_lease_for_test(WRITER);
    let switch = Arc::new(Switch(AtomicBool::new(true)));
    let signer = crate::adapters::rap::AgentSigner::from_signing_key(
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32]),
    );
    let local = signer.identity().peer_id.clone();
    let lane = Arc::new(ShareLane::new(
        signer,
        Arc::new(Wire {
            net: net.clone(),
            me: local.clone(),
        }),
        Arc::new(|| 1_000),
        Arc::new(crate::adapters::rap::FeedLanes::default()),
    ));
    let composed = compose_with(
        &server,
        dir.path(),
        local.clone(),
        authority,
        roles,
        switch.clone(),
        lane,
    )
    .expect("a daemon with a receiver composes");
    net.doors
        .lock()
        .insert(local.clone(), composed.host.clone() as Arc<dyn ShareDoor>);
    Rig {
        server,
        host: composed.host,
        switch,
        local,
        _dir: dir,
    }
}

fn view() -> RoleSet {
    RoleSet::EMPTY.with(Role::View)
}

fn control() -> RoleSet {
    view().with(Role::Control)
}

/// A host paired with the hosts named by seed, alone on its wire.
fn rig(paired: &[u8], roles: RoleSet) -> Rig {
    rig_on(&Arc::new(Net::default()), 9, paired, roles)
}

impl Rig {
    fn inner(&self) -> &Arc<Inner> {
        &self.host.inner
    }

    /// A link for `audience`, minted as the writer does.
    fn mint(&self, audience: &PeerId) -> Minted {
        self.mint_as(audience, Role::View)
    }

    fn mint_as(&self, audience: &PeerId, role: Role) -> Minted {
        self.inner().world.refresh(std::slice::from_ref(audience));
        let request = MintRequest {
            role,
            options: GrantOptions::default(),
            audience: audience.clone(),
            lease_generation: WRITER,
        };
        let now = self.inner().clock.now();
        self.inner()
            .issuer
            .lock()
            .mint(request, now)
            .expect("minted")
    }

    async fn handle(&self, from: &PeerId, op: ShareOp) -> ShareReply {
        let frame = ShareFrame {
            to: self.local.clone(),
            op,
        };
        self.host.handle(from, frame).await
    }

    async fn claim(&self, from: &PeerId, minted: &Minted, proof: &HolderProof) -> ShareReply {
        let body = ClaimBody {
            link: minted.id,
            secret: minted.link.secret().clone(),
            proof: proof.clone(),
        };
        self.handle(from, ShareOp::Claim(body)).await
    }
}

fn resume_body(minted: &Minted, proof: &HolderProof, generation: u64) -> ResumeBody {
    ResumeBody {
        link: minted.id,
        proof: proof.clone(),
        generation,
        cursor: crate::adapters::share::Cursor {
            snapshot: 0,
            seq: 0,
        },
    }
}

fn granted_control(generation: u64) -> ShareReply {
    ShareReply::Granted(GrantFacts {
        role: Role::Control,
        dialogs: false,
        generation,
    })
}

fn granted(generation: u64) -> ShareReply {
    ShareReply::Granted(GrantFacts {
        role: Role::View,
        dialogs: false,
        generation,
    })
}

fn refusal(why: ShareRefusal) -> ShareReply {
    ShareReply::Refused(why)
}

// ── The issuer's door ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn only_the_audience_with_the_secret_claims_and_a_frame_of_the_issuers_kind_is_refused() {
    let rig = rig(&[1, 2], view());
    let minted = rig.mint(&peer(1));
    let proof = HolderProof::random();

    // Another paired host holding the link text is not its audience, and does not burn it.
    assert_eq!(
        rig.claim(&peer(2), &minted, &proof).await,
        refusal(ShareRefusal::NotAudience)
    );
    // The claim answers what it granted, and nothing the holder could not already know.
    assert_eq!(rig.claim(&peer(1), &minted, &proof).await, granted(0));
    assert_eq!(
        rig.claim(&peer(1), &minted, &proof).await,
        refusal(ShareRefusal::Expired),
        "a link is claimed once"
    );

    // The issuer's own frames are never taken from anybody at the issuer's door.
    let chunk = ChunkBody {
        link: minted.id,
        snapshot: 1,
        index: 0,
        last: true,
        data: ChunkData::new(vec![1]).unwrap(),
    };
    assert_eq!(
        rig.handle(&peer(1), ShareOp::Chunk(chunk)).await,
        refusal(ShareRefusal::Expired),
        "no reader of this host's is open to take it"
    );
}

#[tokio::test]
async fn a_bound_holders_stop_and_decision_are_checked_as_the_holders_and_a_view_link_has_neither()
{
    let rig = rig(&[1, 2], view());
    let minted = rig.mint(&peer(1));
    let proof = HolderProof::random();
    assert_eq!(rig.claim(&peer(1), &minted, &proof).await, granted(0));

    let pull = || {
        ShareOp::Pull(PullBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
            cursor: crate::adapters::share::Cursor {
                snapshot: 0,
                seq: 0,
            },
        })
    };
    let stop = || {
        ShareOp::Stop(StopBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
            turn: 1,
        })
    };
    let decide = || {
        ShareOp::Decide(DecideBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
            request: "r".into(),
            offer: "o".into(),
            decision: Decision::Deny,
        })
    };
    for op in [stop(), decide()] {
        assert_eq!(
            rig.handle(&peer(1), op.clone()).await,
            refusal(ShareRefusal::NotPermitted),
            "the holder, but a view link stops nothing and decides nothing"
        );
        assert_eq!(
            rig.handle(&peer(2), op).await,
            refusal(ShareRefusal::NotAudience),
            "a host that is not the holder is told so"
        );
    }
    assert_eq!(rig.handle(&peer(1), pull()).await, ShareReply::Accepted);
    assert_eq!(
        rig.handle(&peer(2), pull()).await,
        refusal(ShareRefusal::NotAudience)
    );
    // The holder resumes on a newer connection; the old one is then superseded.
    let newer = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(rig.handle(&peer(1), newer).await, granted(1));
    assert_eq!(
        rig.handle(&peer(1), pull()).await,
        refusal(ShareRefusal::Superseded)
    );
}

#[tokio::test]
async fn the_holder_ends_its_own_link_and_nobody_else_can() {
    let rig = rig(&[1, 2], view());
    let minted = rig.mint(&peer(1));
    let proof = HolderProof::random();
    assert_eq!(rig.claim(&peer(1), &minted, &proof).await, granted(0));
    let revoke = || {
        ShareOp::Revoke(RevokeBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
        })
    };
    assert_eq!(
        rig.handle(&peer(2), revoke()).await,
        refusal(ShareRefusal::NotAudience)
    );
    assert_eq!(rig.handle(&peer(1), revoke()).await, ShareReply::Accepted);
    let resume = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(
        rig.handle(&peer(1), resume).await,
        refusal(ShareRefusal::Expired)
    );
}

#[tokio::test]
async fn retiring_the_session_ends_every_grant_of_it() {
    let rig = rig(&[1, 2], view());
    let first = rig.mint(&peer(1));
    let second = rig.mint(&peer(2));
    let proof = HolderProof::random();
    assert_eq!(rig.claim(&peer(1), &first, &proof).await, granted(0));

    rig.inner().retire(EndReason::SessionEnded);

    let resume = ShareOp::Resume(resume_body(&first, &proof, 1));
    assert_eq!(
        rig.handle(&peer(1), resume).await,
        refusal(ShareRefusal::Expired)
    );
    assert_eq!(
        rig.claim(&peer(2), &second, &HolderProof::random()).await,
        refusal(ShareRefusal::Expired),
        "an unclaimed link is as final"
    );
}

#[tokio::test]
async fn the_writer_leaving_does_not_end_a_link_it_made() {
    let rig = rig(&[1], view());
    let minted = rig.mint(&peer(1));
    rig.server.lose_writer_lease_for_test(WRITER);
    assert_eq!(
        rig.claim(&peer(1), &minted, &HolderProof::random()).await,
        granted(0),
        "closing the terminal that made it ends nothing"
    );
}

#[tokio::test]
async fn turning_sharing_off_ends_every_grant_and_the_door_says_off() {
    let rig = rig(&[1], view());
    let minted = rig.mint(&peer(1));
    let proof = HolderProof::random();
    rig.switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    assert_eq!(rig.claim(&peer(1), &minted, &proof).await, granted(0));

    assert!(ShareDoor::enabled(rig.host.as_ref()).await);
    let off = rig.host.enable(false, WRITER).await;
    assert!(
        matches!(off, ShareOutcome::Status { enabled: false, .. }),
        "{off:?}"
    );
    assert!(!ShareDoor::enabled(rig.host.as_ref()).await);
    let resume = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(
        rig.handle(&peer(1), resume).await,
        refusal(ShareRefusal::Off)
    );
}

#[tokio::test]
async fn a_switch_found_off_by_a_frame_ends_the_grants_for_good_whoever_turned_it_off() {
    let rig = rig(&[1], view());
    rig.switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    let minted = rig.mint(&peer(1));
    let proof = HolderProof::random();
    assert_eq!(rig.claim(&peer(1), &minted, &proof).await, granted(0));

    // Another daemon of the same user (or an edit by hand) turns it off; this one is not told.
    rig.switch.0.store(false, Ordering::SeqCst);
    assert!(!ShareDoor::enabled(rig.host.as_ref()).await, "found off");
    // Turned on again by whoever: the old link and its bound holder open nothing.
    rig.switch.0.store(true, Ordering::SeqCst);
    let resume = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(
        rig.handle(&peer(1), resume).await,
        refusal(ShareRefusal::Expired)
    );
    assert_eq!(
        rig.claim(&peer(1), &rig.mint(&peer(1)), &HolderProof::random())
            .await,
        granted(0),
        "a fresh link made after it was on again works"
    );
}

#[tokio::test]
async fn the_switch_is_changed_only_by_the_live_writer() {
    let rig = rig(&[1], view());
    rig.switch.0.store(false, Ordering::SeqCst);
    rig.server.lose_writer_lease_for_test(WRITER);
    let outcome = rig.host.enable(true, WRITER).await;
    assert_eq!(
        outcome,
        ShareOutcome::Refused {
            reason: NOT_WRITER.to_owned()
        }
    );
    assert!(!rig.switch.enabled(), "the setting was not written");
}

#[tokio::test]
async fn minting_needs_the_switch_a_paired_host_and_a_role_that_is_on() {
    let rig = rig(&[], view());
    rig.switch.0.store(false, Ordering::SeqCst);
    let refused_with = |outcome: ShareOutcome| match outcome {
        ShareOutcome::Refused { reason } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };
    // Off: nothing is made.
    let off = rig.host.mint(Role::View, false, None, WRITER).await;
    assert_eq!(refused_with(off), SHARING_OFF);

    rig.switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    // An alias no pairing has, and a daemon with no pairings at all.
    let unknown = rig
        .host
        .mint(Role::View, false, Some("nobody".into()), WRITER)
        .await;
    assert!(refused_with(unknown).contains("No paired host"));
    let none = rig.host.mint(Role::View, false, None, WRITER).await;
    assert!(refused_with(none).contains("No host is paired"));

    // Deciding a dialog is an option of control: a view link that promises it is not made.
    let paired = self::rig(&[1], control());
    paired.inner().world.refresh(&[peer(1)]);
    let view_with_dialogs = paired.host.mint(Role::View, true, None, WRITER).await;
    assert_eq!(
        refused_with(view_with_dialogs),
        crate::adapters::share::issuer::MintRefusal::DialogsNeedControl.words()
    );
    let control_with_dialogs = paired.host.mint(Role::Control, true, None, WRITER).await;
    assert!(
        matches!(control_with_dialogs, ShareOutcome::Minted { ref grant, .. } if grant.dialogs),
        "{control_with_dialogs:?}"
    );

    // The production roles are the active ones: view and control.
    let production = self::rig(&[], ACTIVE_ROLES);
    production
        .switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    match production.host.status(WRITER).await {
        ShareOutcome::Status {
            enabled,
            roles,
            grants,
            ..
        } => {
            assert!(enabled);
            assert_eq!(
                roles,
                vec![Role::View, Role::Control],
                "only an active role is advertised"
            );
            assert!(grants.is_empty());
        }
        other => panic!("expected a status, got {other:?}"),
    }
}

fn row(alias: &str, seed: u8, paired: bool) -> Row {
    Row {
        alias: alias.to_owned(),
        peer: peer(seed),
        grant: paired.then(|| GrantId::parse(format!("g{seed}")).unwrap()),
    }
}

#[test]
fn the_audience_is_the_named_paired_host_or_the_only_one() {
    let rows = [row("a", 1, true), row("b", 2, true), row("c", 3, false)];
    assert_eq!(resolve_audience(&rows, Some("b")), Ok(peer(2)));
    assert!(
        resolve_audience(&rows, Some("c"))
            .unwrap_err()
            .contains("not paired")
    );
    assert!(
        resolve_audience(&rows, Some("z"))
            .unwrap_err()
            .contains("No paired host")
    );
    let several = resolve_audience(&rows, None).unwrap_err();
    assert!(several.contains("Name one: a, b."), "{several}");
    assert_eq!(resolve_audience(&rows[..1], None), Ok(peer(1)));
    assert!(
        resolve_audience(&[], None)
            .unwrap_err()
            .contains("No host is paired")
    );
    let twice = [row("a", 1, true), row("a", 2, true)];
    assert!(
        resolve_audience(&twice, Some("a"))
            .unwrap_err()
            .contains("More than one")
    );
}

#[tokio::test]
async fn the_writers_list_shows_grants_by_roster_name_and_revokes_one_by_its_id() {
    let rig = rig(&[1, 2], view());
    rig.switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    let kept = rig.mint(&peer(1));
    let ended = rig.mint(&peer(2));

    let ShareOutcome::Status { grants, .. } = rig.host.status(WRITER).await else {
        panic!("a status");
    };
    assert_eq!(grants.len(), 2);
    assert!(grants.iter().all(|row| row.audience.starts_with("host-")));

    let outcome = rig.host.revoke(&ended.id.display_id(), WRITER).await;
    assert_eq!(
        outcome,
        ShareOutcome::Revoked {
            link_id: ended.id.display_id()
        }
    );
    assert_eq!(
        rig.claim(&peer(2), &ended, &HolderProof::random()).await,
        refusal(ShareRefusal::Expired)
    );
    assert_eq!(
        rig.claim(&peer(1), &kept, &HolderProof::random()).await,
        granted(0),
        "the other link is untouched"
    );
    let unknown = rig.host.revoke("zzzzzzzz", WRITER).await;
    assert!(matches!(unknown, ShareOutcome::Refused { .. }));
    rig.server.lose_writer_lease_for_test(WRITER);
    let gone = rig.host.revoke(&kept.id.display_id(), WRITER).await;
    assert_eq!(
        gone,
        ShareOutcome::Refused {
            reason: NOT_WRITER.to_owned()
        }
    );
}

/// An authority that can be held inside a pairing read.
struct Gated {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl GrantAuthority for Gated {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        let _ = self.entered.send(());
        let _ = self.release.lock().recv_timeout(Duration::from_secs(10));
        None
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clear_waits_on_table_edits_only_never_on_a_pairing_read() {
    let rig = rig(&[1], view());
    let (entered, entered_rx) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    // Swap in an authority whose pairing read is held open, as another process holding the
    // roster lock would hold it.
    let gated = Arc::new(Gated {
        entered,
        release: Mutex::new(release_rx),
    });
    let held = DaemonWorld {
        server: rig.inner().world.server.clone(),
        receiver: rig.inner().world.receiver.clone(),
        authority: gated,
        workspace: rig._dir.path().to_path_buf(),
        paired: RwLock::new(Vec::new()),
    };
    let reading = tokio::task::spawn_blocking(move || held.refresh(&[peer(1)]));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the read began");

    // While the read is open the issuer's lock is free: retiring the session returns.
    let inner = rig.inner().clone();
    let (done, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        inner.retire(EndReason::SessionEnded);
        let _ = done.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("retire waited on a pairing read");
    release.send(()).unwrap();
    reading.await.unwrap();
}

// ── Two hosts: a reader on one watches the session of the other ─────────────────────────

struct Pair {
    srv: Rig,
    hq: Rig,
    net: Arc<Net>,
    events: tokio::sync::mpsc::Receiver<DaemonFrame>,
}

async fn pair() -> Pair {
    pair_with(view()).await
}

async fn pair_with(roles: RoleSet) -> Pair {
    let net = Arc::new(Net::default());
    let srv = rig_on(&net, 9, &[8], roles);
    let hq = rig_on(&net, 8, &[9], roles);
    for rig in [&srv, &hq] {
        rig.switch
            .set(true, &WriterLease::authenticated(WRITER))
            .unwrap();
    }
    srv.server
        .set_transcript_for_test(vec![
            ChatMessage {
                id: "u1".into(),
                role: MessageRole::User,
                content: "please look".into(),
                ..Default::default()
            },
            ChatMessage {
                id: "a1".into(),
                role: MessageRole::Assistant,
                content: HISTORY.into(),
                ..Default::default()
            },
        ])
        .await;
    let events = hq
        .server
        .attach_for_test(WRITER, AttachMode::ReadWrite, ConnectionTier::TrustedLocal)
        .await;
    Pair {
        srv,
        hq,
        net,
        events,
    }
}

impl Pair {
    /// The next reader event the writer's connection is sent.
    async fn next(&mut self) -> ReaderEvent {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), self.events.recv())
                .await
                .expect("an event arrives in time")
                .expect("the connection is open");
            if let DaemonFrame::ShareReader { event } = frame {
                return event;
            }
        }
    }

    /// Events up to and including the first that satisfies `done`.
    async fn until(&mut self, done: impl Fn(&ReaderEvent) -> bool) -> Vec<ReaderEvent> {
        let mut seen = Vec::new();
        loop {
            let event = self.next().await;
            let stop = done(&event);
            seen.push(event);
            if stop {
                return seen;
            }
        }
    }

    /// The next refusal of an act of the reader.
    async fn not_done(&mut self) -> (ReaderAct, String) {
        let events = self
            .until(|event| matches!(event, ReaderEvent::NotDone { .. }))
            .await;
        match events.last() {
            Some(ReaderEvent::NotDone { act, reason }) => (*act, reason.clone()),
            other => panic!("expected NotDone, got {other:?}"),
        }
    }

    async fn nothing_more(&mut self) {
        let waited = tokio::time::timeout(Duration::from_millis(400), self.events.recv()).await;
        if let Ok(Some(DaemonFrame::ShareReader { event })) = waited {
            panic!("an event nobody expected: {event:?}");
        }
    }

    async fn open(&self) -> (Minted, ShareOutcome) {
        self.open_as(Role::View).await
    }

    async fn open_as(&self, role: Role) -> (Minted, ShareOutcome) {
        let minted = self.srv.mint_as(&self.hq.local, role);
        let link = LinkText::new(&minted.link);
        let opened = self.hq.host.open(&link, WRITER).await;
        (minted, opened)
    }
}

fn text_event(text: &str) -> RawEvent {
    RawEvent {
        conversation_id: Some("conv".into()),
        timestamp_ms: 1,
        kind: RawEventKind::Provider(StreamChunk::Text {
            content: text.to_owned(),
            parent_tool_use_id: None,
        }),
    }
}

fn is_live(event: &ReaderEvent) -> bool {
    matches!(event, ReaderEvent::State(ReaderState::Live))
}

fn rows_text(events: &[ReaderEvent]) -> Vec<(bool, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ReaderEvent::Rows { reset, rows, .. } => Some(
                rows.iter()
                    .map(|row| (*reset, row.text.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_shows_the_history_first_then_each_live_entry_once() {
    let mut pair = pair().await;
    let (_, opened) = pair.open().await;
    assert_eq!(opened, ShareOutcome::Done);

    let load = pair.until(is_live).await;
    assert!(matches!(
        load[0],
        ReaderEvent::State(ReaderState::Connecting { .. })
    ));
    let history = rows_text(&load);
    assert!(
        history.contains(&(true, HISTORY.to_owned())),
        "the first load is a reset with the history: {history:?}"
    );

    pair.srv.inner().publish(&text_event(LIVE)).await;
    let live = pair
        .until(|event| matches!(event, ReaderEvent::Rows { .. }))
        .await;
    assert_eq!(rows_text(&live), vec![(false, LIVE.to_owned())]);
    pair.nothing_more().await;

    // The next words of the same response grow the same row.
    pair.srv.inner().publish(&text_event(AGAIN)).await;
    let more = pair
        .until(|event| matches!(event, ReaderEvent::Rows { .. }))
        .await;
    assert_eq!(
        rows_text(&more),
        vec![(false, format!("{LIVE}{AGAIN}"))],
        "an entry is shown once, as the open row it extends"
    );
    pair.nothing_more().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partition_is_disconnected_not_ended_and_a_resume_continues_without_repeating() {
    let mut pair = pair().await;
    pair.open().await;
    pair.until(is_live).await;
    // The pull that asks for the next entry leaves hq after `Live` is shown: let it land at srv
    // before the cut, so the cut falls on a later one.
    pair.nothing_more().await;

    // hq's answers cannot reach srv: srv's entry arrives, hq's pull for the next does not.
    *pair.net.cut_to.lock() = Some(pair.srv.local.clone());
    pair.srv.inner().publish(&text_event(LIVE)).await;
    let seen = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Disconnected)))
        .await;
    assert_eq!(rows_text(&seen), vec![(false, LIVE.to_owned())]);
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. }))),
        "a break is never an end"
    );

    *pair.net.cut_to.lock() = None;
    // The reader also tries again by itself with a growing wait; either way it is one attempt.
    let _ = pair.hq.host.resume(WRITER).await;
    pair.until(is_live).await;
    pair.srv.inner().publish(&text_event(AGAIN)).await;
    let after = pair
        .until(|event| matches!(event, ReaderEvent::Rows { .. }))
        .await;
    assert_eq!(
        rows_text(&after),
        vec![(false, format!("{LIVE}{AGAIN}"))],
        "the entry before the break is not shown again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_writer_revoking_the_link_ends_the_reader_and_the_old_link_is_final() {
    let mut pair = pair().await;
    let (minted, _) = pair.open().await;
    pair.until(is_live).await;

    let outcome = pair.srv.host.revoke(&minted.id.display_id(), WRITER).await;
    assert!(
        matches!(outcome, ShareOutcome::Revoked { .. }),
        "{outcome:?}"
    );
    let ended = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. })))
        .await;
    assert_eq!(
        ended.last(),
        Some(&ReaderEvent::State(ReaderState::Ended {
            why: EndReason::LinkRevoked
        }))
    );
    // Nothing of the session reaches a reader that was ended.
    pair.srv.inner().publish(&text_event(LIVE)).await;
    pair.nothing_more().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sharing_found_off_on_the_issuer_ends_the_reader_with_its_reason() {
    let mut pair = pair().await;
    pair.open().await;
    pair.until(is_live).await;

    pair.srv.switch.0.store(false, Ordering::SeqCst);
    assert!(!ShareDoor::enabled(pair.srv.host.as_ref()).await);
    let ended = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. })))
        .await;
    assert_eq!(
        ended.last(),
        Some(&ReaderEvent::State(ReaderState::Ended {
            why: EndReason::SharingOff
        }))
    );
}

/// A reader believes the host that issued its link and no other: another paired host's end
/// (or chunk, or delta) for the same link is refused, and the reader goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_believes_only_the_host_that_issued_its_link() {
    let mut pair = pair().await;
    let (minted, _) = pair.open().await;
    pair.until(is_live).await;
    let end = ShareOp::End(EndBody {
        link: minted.id,
        why: EndReason::SharingOff,
    });
    assert_eq!(
        pair.hq.handle(&peer(77), end).await,
        refusal(ShareRefusal::NotAudience)
    );
    assert_eq!(
        pair.hq.inner().reader_state(WRITER),
        Some(ReaderState::Live),
        "a stranger's end changed nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_belongs_to_the_writer_that_opened_it() {
    let mut pair = pair().await;
    pair.open().await;
    pair.until(is_live).await;

    assert!(pair.hq.inner().reader_state(WRITER).is_some());
    assert_eq!(
        pair.hq.inner().reader_state(WRITER + 1),
        None,
        "another connection sees no reader"
    );

    // Its writer leaves: the next frame finds nothing to show it to, and the reader and its
    // proof are gone, not inherited by whoever writes next.
    pair.hq.server.lose_writer_lease_for_test(WRITER);
    pair.srv.inner().publish(&text_event(LIVE)).await;
    pair.nothing_more().await;
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while pair.hq.inner().reader.lock().is_some() {
        assert!(
            tokio::time::Instant::now() < end,
            "the reader was not dropped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_link_of_this_host_a_stranger_or_a_second_reader_is_refused_with_its_remedy() {
    let pair = pair().await;
    let reason = |outcome: ShareOutcome| match outcome {
        ShareOutcome::Refused { reason } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let own = pair.hq.mint(&pair.srv.local);
    let own_link = LinkText::new(&own.link);
    assert!(reason(pair.hq.host.open(&own_link, WRITER).await).contains("made by this host"));
    assert!(
        reason(
            pair.hq
                .host
                .open(
                    &LinkText::from_pasted("rustain://watch/nope".into()),
                    WRITER
                )
                .await
        )
        .contains("not a link")
    );

    let (_, first) = pair.open().await;
    assert_eq!(first, ShareOutcome::Done);
    let (_, second) = pair.open().await;
    assert!(reason(second).contains("already open"));
}

/// The claim consumes the link before the first load is cut. When the load cannot be cut the
/// grant ends with the answer, instead of leaving a spent link nobody can use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_whose_first_load_cannot_be_cut_ends_the_grant() {
    let mut pair = pair().await;
    pair.srv
        .server
        .set_conversation_id_for_test("x".repeat(9 << 20))
        .await;
    let (_, opened) = pair.open().await;
    assert_eq!(opened, ShareOutcome::Done);
    pair.until(|event| matches!(event, ReaderEvent::State(ReaderState::Failed { .. })))
        .await;
    let now = pair.srv.inner().clock.now();
    assert!(
        pair.srv.inner().issuer.lock().list(now).is_empty(),
        "the spent link is not left listed"
    );
}

/// Sharing turned off by something this daemon did not do itself (here: the setting changed
/// under it) ends the grants before the next entry goes to a waiting holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fence_made_elsewhere_is_found_before_the_next_entry_is_sent() {
    let mut pair = pair().await;
    pair.open().await;
    pair.until(is_live).await;
    pair.nothing_more().await;

    pair.srv
        .switch
        .set(false, &WriterLease::authenticated(WRITER))
        .unwrap();
    pair.srv.inner().publish(&text_event(LIVE)).await;
    let seen = pair
        .until(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. })))
        .await;
    assert!(
        rows_text(&seen).is_empty(),
        "the entry that followed the fence went out: {seen:?}"
    );
}

// ── Control: stop and say ───────────────────────────────────────────────────────────────

fn stop_of(minted: &Minted, proof: &HolderProof, turn: u64) -> ShareOp {
    ShareOp::Stop(StopBody {
        link: minted.id,
        proof: proof.clone(),
        generation: 0,
        turn,
    })
}

#[tokio::test]
async fn a_stop_names_one_turn_and_a_stale_one_spares_the_successor() {
    let rig = rig(&[1], control());
    let minted = rig.mint_as(&peer(1), Role::Control);
    let proof = HolderProof::random();
    assert_eq!(
        rig.claim(&peer(1), &minted, &proof).await,
        granted_control(0)
    );

    let first = CancellationToken::new();
    let first_turn = rig.server.begin_turn_for_test(&first).await;
    rig.server.end_turn_for_test(first_turn).await;
    let successor = CancellationToken::new();
    let successor_turn = rig.server.begin_turn_for_test(&successor).await;

    assert_eq!(
        rig.handle(&peer(1), stop_of(&minted, &proof, first_turn.0))
            .await,
        refusal(ShareRefusal::Stale)
    );
    assert!(!successor.is_cancelled(), "the successor is not stopped");
    assert_eq!(
        rig.handle(&peer(1), stop_of(&minted, &proof, successor_turn.0))
            .await,
        ShareReply::Accepted
    );
    assert!(successor.is_cancelled() && !first.is_cancelled());
}

#[tokio::test]
async fn only_a_live_control_link_of_its_own_holder_stops_a_turn() {
    let rig = rig(&[1, 2], control());
    let view_link = rig.mint(&peer(1));
    let view_proof = HolderProof::random();
    assert_eq!(
        rig.claim(&peer(1), &view_link, &view_proof).await,
        granted(0)
    );
    let control_link = rig.mint_as(&peer(1), Role::Control);
    let proof = HolderProof::random();
    assert_eq!(
        rig.claim(&peer(1), &control_link, &proof).await,
        granted_control(0)
    );

    let token = CancellationToken::new();
    let turn = rig.server.begin_turn_for_test(&token).await;
    // A view link, even by a frame no honest reader would send.
    assert_eq!(
        rig.handle(&peer(1), stop_of(&view_link, &view_proof, turn.0))
            .await,
        refusal(ShareRefusal::NotPermitted)
    );
    // Another host, a wrong proof.
    assert_eq!(
        rig.handle(&peer(2), stop_of(&control_link, &proof, turn.0))
            .await,
        refusal(ShareRefusal::NotAudience)
    );
    assert!(matches!(
        rig.handle(
            &peer(1),
            stop_of(&control_link, &HolderProof::random(), turn.0)
        )
        .await,
        ShareReply::Refused(_)
    ));
    assert!(!token.is_cancelled(), "nothing above stopped anything");

    // The link ended: its stop is final too.
    let ended = rig.inner().issuer.lock().revoke(&control_link.id);
    assert!(ended.is_some());
    assert_eq!(
        rig.handle(&peer(1), stop_of(&control_link, &proof, turn.0))
            .await,
        refusal(ShareRefusal::Expired)
    );
    assert!(!token.is_cancelled());
}

#[tokio::test]
async fn a_stop_with_sharing_off_stops_nothing() {
    let rig = rig(&[1], control());
    let minted = rig.mint_as(&peer(1), Role::Control);
    let proof = HolderProof::random();
    assert_eq!(
        rig.claim(&peer(1), &minted, &proof).await,
        granted_control(0)
    );
    let token = CancellationToken::new();
    let turn = rig.server.begin_turn_for_test(&token).await;
    rig.switch.0.store(false, Ordering::SeqCst);
    assert_eq!(
        rig.handle(&peer(1), stop_of(&minted, &proof, turn.0)).await,
        refusal(ShareRefusal::Off)
    );
    assert!(!token.is_cancelled());
}

fn said(
    events: &[ReaderEvent],
) -> Vec<(u32, String, crate::adapters::daemon::protocol::SendState)> {
    events
        .iter()
        .filter_map(|event| match event {
            ReaderEvent::Said { say, words, state } => Some((*say, words.clone(), *state)),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_control_reader_is_told_its_role_and_follows_the_running_turn() {
    let mut pair = pair_with(control()).await;
    let (_, opened) = pair.open_as(Role::Control).await;
    assert_eq!(opened, ShareOutcome::Done);
    let load = pair.until(is_live).await;
    let granted_at = load
        .iter()
        .position(|event| {
            matches!(
                event,
                ReaderEvent::Granted {
                    role: Role::Control,
                    dialogs: false
                }
            )
        })
        .expect("the role is told");
    let first_rows = load
        .iter()
        .position(|event| matches!(event, ReaderEvent::Rows { .. }));
    assert!(
        first_rows.is_none_or(|rows| granted_at < rows),
        "before the rows"
    );
    assert!(
        !load.iter().any(|event| matches!(
            event,
            ReaderEvent::Turn {
                generation: Some(_)
            }
        )),
        "an idle agent has no turn to show"
    );

    let cancel = CancellationToken::new();
    let turn = pair.srv.server.begin_turn_for_test(&cancel).await;
    let began = pair
        .until(|event| {
            matches!(
                event,
                ReaderEvent::Turn {
                    generation: Some(_)
                }
            )
        })
        .await;
    assert_eq!(
        began.last(),
        Some(&ReaderEvent::Turn {
            generation: Some(turn.0)
        })
    );

    assert_eq!(pair.hq.host.stop(turn.0, WRITER).await, ShareOutcome::Done);
    tokio::time::timeout(Duration::from_secs(10), cancel.cancelled())
        .await
        .expect("srv's turn was stopped");

    pair.srv.server.end_turn_for_test(turn).await;
    let ended = pair
        .until(|event| matches!(event, ReaderEvent::Turn { generation: None }))
        .await;
    assert!(!ended.is_empty());
    // The turn is over: stopping it again is refused on the reader, before anything is sent.
    assert_eq!(pair.hq.host.stop(turn.0, WRITER).await, ShareOutcome::Done);
    let (act, reason) = pair.not_done().await;
    assert_eq!(act, ReaderAct::Stop);
    assert!(reason.contains("no longer running"), "{reason}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_reader_has_no_stop_and_hears_of_no_turn() {
    let mut pair = pair_with(control()).await;
    let (_, opened) = pair.open_as(Role::View).await;
    assert_eq!(opened, ShareOutcome::Done);
    let load = pair.until(is_live).await;
    assert!(load.contains(&ReaderEvent::Granted {
        role: Role::View,
        dialogs: false
    }));
    let cancel = CancellationToken::new();
    let turn = pair.srv.server.begin_turn_for_test(&cancel).await;
    pair.nothing_more().await;
    assert_eq!(pair.hq.host.stop(turn.0, WRITER).await, ShareOutcome::Done);
    let (act, reason) = pair.not_done().await;
    assert_eq!(act, ReaderAct::Stop);
    assert!(reason.contains("view-only"), "{reason}");
    assert!(!cancel.is_cancelled());
}

/// The paired conversation of the reader's host, scripted.
#[derive(Default)]
struct FakeSay {
    submitted: Mutex<Vec<(PeerId, String, DeliveryMode, Option<ThreadId>)>>,
    news: Mutex<std::collections::VecDeque<Observation>>,
}

#[async_trait]
impl SayPort for FakeSay {
    async fn submit(
        &self,
        peer: &PeerId,
        body: String,
        mode: DeliveryMode,
        thread: Option<ThreadId>,
    ) -> Result<Sent, String> {
        self.submitted
            .lock()
            .push((peer.clone(), body, mode, thread));
        Ok(Sent {
            attempt: AttemptId::parse("attempt-1").unwrap(),
            thread: ThreadId::parse("thread-1").unwrap(),
        })
    }

    async fn observe(&self, _: &AttemptId, _: usize, _: Duration) -> Option<Observation> {
        let next = self.news.lock().pop_front();
        match next {
            Some(news) => Some(news),
            None => std::future::pending().await,
        }
    }
}

fn held_news() -> Observation {
    Observation {
        events: vec![Observed {
            receipt: DeliveryReceipt::Held(HeldReason::UnsolicitedDefault),
            late: false,
        }],
        next: 1,
        terminal: false,
        decision_pending: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_say_is_a_paired_message_to_srv_and_a_held_one_reads_as_held() {
    let mut pair = pair_with(control()).await;
    let say = Arc::new(FakeSay::default());
    say.news.lock().push_back(held_news());
    pair.hq.inner().say.set(say.clone()).ok().unwrap();
    pair.open_as(Role::Control).await;
    pair.until(is_live).await;

    for (number, mode) in [
        DeliveryMode::Steer,
        DeliveryMode::Queue,
        DeliveryMode::Interrupt,
    ]
    .into_iter()
    .zip(1..)
    .map(|(mode, number)| (number, mode))
    {
        assert_eq!(
            pair.hq
                .host
                .say(&PrivateText::new("look again"), mode, number, WRITER)
                .await,
            ShareOutcome::Done,
            "{mode:?}"
        );
        // One at a time: the thread the first opens is the one the next continues.
        tokio::time::timeout(Duration::from_secs(10), async {
            while say.submitted.lock().len() < number as usize {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the say was submitted");
    }
    let told = pair
        .until(|event| matches!(event, ReaderEvent::Said { .. }))
        .await;
    let words = said(&told);
    assert_eq!(words.len(), 1);
    assert!((1..=3).contains(&words[0].0), "the number of its say");
    assert!(words[0].1.starts_with("held"), "{:?}", words[0]);
    assert_eq!(
        words[0].2,
        crate::adapters::daemon::protocol::SendState::Held
    );

    let submitted = say.submitted.lock().clone();
    assert_eq!(submitted.len(), 3);
    for (peer, body, _, _) in &submitted {
        assert_eq!(peer, &pair.srv.local, "to the host that made the link");
        assert_eq!(body, "look again");
    }
    assert_eq!(
        submitted.iter().map(|sent| sent.2).collect::<Vec<_>>(),
        vec![
            DeliveryMode::Steer,
            DeliveryMode::Queue,
            DeliveryMode::Interrupt
        ]
    );
    assert_eq!(submitted[0].3, None, "the first words open a thread");
    assert_eq!(
        submitted[1].3,
        Some(ThreadId::parse("thread-1").unwrap()),
        "later words continue it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_said_without_control_without_words_or_as_a_hold() {
    let mut pair = pair_with(control()).await;
    let say = Arc::new(FakeSay::default());
    pair.hq.inner().say.set(say.clone()).ok().unwrap();
    // No reader yet: there is no one to tell.
    assert!(matches!(
        pair.hq
            .host
            .say(&PrivateText::new("hi"), DeliveryMode::Steer, 1, WRITER)
            .await,
        ShareOutcome::Refused { .. }
    ));
    pair.open_as(Role::View).await;
    pair.until(is_live).await;
    assert_eq!(
        pair.hq
            .host
            .say(&PrivateText::new("hi"), DeliveryMode::Steer, 1, WRITER)
            .await,
        ShareOutcome::Done
    );
    let (act, reason) = pair.not_done().await;
    assert_eq!(act, ReaderAct::Say(1));
    assert!(reason.contains("view-only"), "{reason}");
    assert!(say.submitted.lock().is_empty());
    pair.hq.host.close(WRITER).await;

    pair.open_as(Role::Control).await;
    pair.until(is_live).await;
    for (number, (text, mode)) in (2..).zip([("", DeliveryMode::Steer), ("hi", DeliveryMode::Hold)])
    {
        assert_eq!(
            pair.hq
                .host
                .say(&PrivateText::new(text), mode, number, WRITER)
                .await,
            ShareOutcome::Done
        );
        let (act, _) = pair.not_done().await;
        assert_eq!(act, ReaderAct::Say(number), "{text:?} {mode:?}");
    }
    assert_eq!(
        pair.hq
            .host
            .say(&PrivateText::new("hi"), DeliveryMode::Steer, 4, WRITER)
            .await,
        ShareOutcome::Done
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while say.submitted.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the honest say was submitted");
    assert_eq!(
        say.submitted.lock().len(),
        1,
        "only the one honest say left"
    );
    // A writer that lost the lease says nothing.
    pair.hq.server.lose_writer_lease_for_test(WRITER);
    assert!(matches!(
        pair.hq
            .host
            .say(&PrivateText::new("hi"), DeliveryMode::Steer, 5, WRITER)
            .await,
        ShareOutcome::Refused { .. }
    ));
    assert_eq!(say.submitted.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_that_has_ended_is_told_of_no_turn() {
    let mut pair = pair_with(control()).await;
    let (minted, _) = pair.open_as(Role::Control).await;
    pair.until(is_live).await;
    let outcome = pair.srv.host.revoke(&minted.id.display_id(), WRITER).await;
    assert!(
        matches!(outcome, ShareOutcome::Revoked { .. }),
        "{outcome:?}"
    );
    pair.until(|event| matches!(event, ReaderEvent::State(ReaderState::Ended { .. })))
        .await;
    let turns = |pair: &Pair| {
        pair.net
            .sent
            .lock()
            .iter()
            .filter(|(_, op)| matches!(op, ShareOp::Turn(_)))
            .count()
    };
    let before = turns(&pair);
    let cancel = CancellationToken::new();
    pair.srv.server.begin_turn_for_test(&cancel).await;
    pair.nothing_more().await;
    assert_eq!(
        turns(&pair),
        before,
        "a frame crossed to a holder whose grant ended"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_from_another_host_is_told_to_srvs_writers() {
    let mut pair = pair_with(control()).await;
    let mut writer = pair
        .srv
        .server
        .attach_for_test(7, AttachMode::ReadWrite, ConnectionTier::TrustedLocal)
        .await;
    pair.open_as(Role::Control).await;
    pair.until(is_live).await;
    let cancel = CancellationToken::new();
    let turn = pair.srv.server.begin_turn_for_test(&cancel).await;
    pair.until(|event| {
        matches!(
            event,
            ReaderEvent::Turn {
                generation: Some(_)
            }
        )
    })
    .await;
    assert_eq!(pair.hq.host.stop(turn.0, WRITER).await, ShareOutcome::Done);
    tokio::time::timeout(Duration::from_secs(10), cancel.cancelled())
        .await
        .expect("the turn was stopped");
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match writer.recv().await {
                Some(DaemonFrame::Event(RawEvent {
                    kind: RawEventKind::SystemNotice { message, .. },
                    ..
                })) if message.contains("link stopped the agent's turn") => return message,
                Some(_) => {}
                None => panic!("the writer's connection closed"),
            }
        }
    })
    .await
    .expect("srv's writer is told");
    assert!(told.contains("host-"), "it names the host: {told}");
}

#[path = "share_dialogs_tests.rs"]
mod dialogs;
