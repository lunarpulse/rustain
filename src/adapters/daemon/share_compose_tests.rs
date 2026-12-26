//! Story 26.4 S1: the daemon's host of guest links, through the issuer, the door a paired
//! holder's frames reach, and the control the writer's surface reaches.
//!
//! The pairing authority, the switch and the roles are test fakes; the issuer, the writer
//! lease, the receiver and the session replacement are the production ones.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::monotonic_ms;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::share::issuer::Minted;
use crate::adapters::share::wire::{ChunkBody, ChunkData};
use crate::adapters::share::{
    ClaimBody, DecideBody, Decision, HolderProof, PullBody, ResumeBody, RevokeBody, StopBody,
};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::LocalPrincipal;
use crate::domain::models::{AppConfig, PortDimension};
use crate::domain::ports::conversation_delivery::QualifiedGrant;
use crate::domain::services::conversation_mailbox::Startup;
use arc_swap::ArcSwap;

const WRITER: u64 = 1;

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

/// Peers 1 and 2 are paired; nobody else is.
struct Paired;

impl GrantAuthority for Paired {
    fn qualified(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        [1u8, 2]
            .into_iter()
            .find(|n| *peer == self::peer(*n))
            .map(|n| QualifiedGrant {
                alias: format!("host-{n}"),
                generation: 1,
                grant: GrantId::parse(format!("g{n}")).unwrap(),
            })
    }
}

#[derive(Default)]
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

struct Rig {
    server: Arc<AttachServer>,
    host: Arc<ShareHost>,
    switch: Arc<Switch>,
    _dir: tempfile::TempDir,
}

fn rig(roles: RoleSet) -> Rig {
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
    server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Paired),
        )
    });
    server.hold_writer_lease_for_test(WRITER);
    let switch = Arc::new(Switch::default());
    let composed = compose_with(
        &server,
        dir.path(),
        peer(9),
        Arc::new(Paired),
        roles,
        switch.clone(),
    )
    .expect("a daemon with a receiver composes");
    Rig {
        server,
        host: composed.host,
        switch,
        _dir: dir,
    }
}

fn view() -> RoleSet {
    RoleSet::EMPTY.with(Role::View)
}

impl Rig {
    /// A link for `audience`, minted as the writer does.
    fn mint(&self, audience: u8) -> Minted {
        let request = MintRequest {
            role: Role::View,
            options: GrantOptions::default(),
            audience: peer(audience),
            lease_generation: WRITER,
        };
        let now = self.host.clock.now();
        self.host.issuer.lock().mint(request, now).expect("minted")
    }

    async fn handle(&self, from: u8, op: ShareOp) -> ShareReply {
        let frame = ShareFrame { to: peer(9), op };
        self.host.handle(&peer(from), frame).await
    }

    async fn claim(&self, from: u8, minted: &Minted, proof: &HolderProof) -> ShareReply {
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

const OK: ShareReply = ShareReply::Accepted;

fn refusal(why: ShareRefusal) -> ShareReply {
    ShareReply::Refused(why)
}

#[tokio::test]
async fn only_the_audience_with_the_secret_claims_and_a_frame_of_the_issuers_kind_is_refused() {
    let rig = rig(view());
    let minted = rig.mint(1);
    let proof = HolderProof::random();

    // Another paired host holding the link text is not its audience, and does not burn it.
    assert_eq!(
        rig.claim(2, &minted, &proof).await,
        refusal(ShareRefusal::NotAudience)
    );
    assert_eq!(rig.claim(1, &minted, &proof).await, OK);
    assert_eq!(
        rig.claim(1, &minted, &proof).await,
        refusal(ShareRefusal::Expired),
        "a link is claimed once"
    );

    // The issuer's own frames are never taken from anybody.
    let chunk = ChunkBody {
        link: minted.id,
        snapshot: 1,
        index: 0,
        last: true,
        data: ChunkData::new(vec![1]).unwrap(),
    };
    assert_eq!(
        rig.handle(1, ShareOp::Chunk(chunk)).await,
        refusal(ShareRefusal::NotPermitted)
    );
}

#[tokio::test]
async fn a_bound_holders_other_operations_are_checked_as_the_holders_and_not_served_here() {
    let rig = rig(view());
    let minted = rig.mint(1);
    let proof = HolderProof::random();
    assert_eq!(rig.claim(1, &minted, &proof).await, OK);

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
    for op in [pull(), stop(), decide()] {
        assert_eq!(
            rig.handle(1, op.clone()).await,
            refusal(ShareRefusal::NotPermitted),
            "the holder, but this slice serves nothing past the claim"
        );
        assert_eq!(
            rig.handle(2, op).await,
            refusal(ShareRefusal::NotAudience),
            "a host that is not the holder is told so"
        );
    }
    // The holder resumes on a newer connection; the old one is then superseded.
    let newer = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(rig.handle(1, newer).await, OK);
    assert_eq!(
        rig.handle(1, pull()).await,
        refusal(ShareRefusal::Superseded)
    );
}

#[tokio::test]
async fn the_holder_ends_its_own_link_and_nobody_else_can() {
    let rig = rig(view());
    let minted = rig.mint(1);
    let proof = HolderProof::random();
    assert_eq!(rig.claim(1, &minted, &proof).await, OK);
    let revoke = || {
        ShareOp::Revoke(RevokeBody {
            link: minted.id,
            proof: proof.clone(),
            generation: 0,
        })
    };
    assert_eq!(
        rig.handle(2, revoke()).await,
        refusal(ShareRefusal::NotAudience)
    );
    assert_eq!(rig.handle(1, revoke()).await, OK);
    let resume = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(rig.handle(1, resume).await, refusal(ShareRefusal::Expired));
}

#[tokio::test]
async fn retiring_the_session_ends_every_grant_of_it() {
    let rig = rig(view());
    let first = rig.mint(1);
    let second = rig.mint(2);
    let proof = HolderProof::random();
    assert_eq!(rig.claim(1, &first, &proof).await, OK);

    rig.host.retire(EndReason::SessionEnded);

    let resume = ShareOp::Resume(resume_body(&first, &proof, 1));
    assert_eq!(rig.handle(1, resume).await, refusal(ShareRefusal::Expired));
    assert_eq!(
        rig.claim(2, &second, &HolderProof::random()).await,
        refusal(ShareRefusal::Expired),
        "an unclaimed link is as final"
    );
}

#[tokio::test]
async fn the_writer_leaving_ends_the_grants_it_made() {
    let rig = rig(view());
    let minted = rig.mint(1);
    rig.server.lose_writer_lease_for_test(WRITER);
    assert_eq!(
        rig.claim(1, &minted, &HolderProof::random()).await,
        refusal(ShareRefusal::Expired),
        "the grant ended with its writer, before the claim was weighed"
    );
}

#[tokio::test]
async fn turning_sharing_off_ends_every_grant_and_the_door_says_off() {
    let rig = rig(view());
    let minted = rig.mint(1);
    let proof = HolderProof::random();
    assert_eq!(rig.claim(1, &minted, &proof).await, OK);

    assert!(
        !ShareDoor::enabled(rig.host.as_ref()).await,
        "off by default"
    );
    let on = rig.host.enable(true, WRITER).await;
    assert!(
        matches!(on, ShareOutcome::Status { enabled: true, .. }),
        "{on:?}"
    );
    assert!(ShareDoor::enabled(rig.host.as_ref()).await);

    let off = rig.host.enable(false, WRITER).await;
    assert!(
        matches!(off, ShareOutcome::Status { enabled: false, .. }),
        "{off:?}"
    );
    assert!(!ShareDoor::enabled(rig.host.as_ref()).await);
    let resume = ShareOp::Resume(resume_body(&minted, &proof, 1));
    assert_eq!(rig.handle(1, resume).await, refusal(ShareRefusal::Expired));
}

#[tokio::test]
async fn the_switch_is_changed_only_by_the_live_writer() {
    let rig = rig(view());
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
    let rig = rig(view());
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

    // The production roles are empty: even a View link is not made.
    let production = self::rig(ACTIVE_ROLES);
    production
        .switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    let status = production.host.status().await;
    match status {
        ShareOutcome::Status {
            enabled,
            roles,
            grants,
            ..
        } => {
            assert!(enabled);
            assert!(
                roles.is_empty(),
                "nothing is advertised before a role is on"
            );
            assert!(grants.is_empty());
        }
        other => panic!("expected a status, got {other:?}"),
    }
}

#[tokio::test]
async fn the_writers_list_shows_grants_by_roster_name_and_revokes_one_by_its_id() {
    let rig = rig(view());
    rig.switch
        .set(true, &WriterLease::authenticated(WRITER))
        .unwrap();
    let kept = rig.mint(1);
    let ended = rig.mint(2);

    let ShareOutcome::Status { grants, .. } = rig.host.status().await else {
        panic!("a status");
    };
    assert_eq!(grants.len(), 2);
    let audiences: Vec<&str> = grants.iter().map(|row| row.audience.as_str()).collect();
    assert!(audiences.contains(&"host-1") && audiences.contains(&"host-2"));

    let outcome = rig.host.revoke(&ended.id.display_id(), WRITER).await;
    assert_eq!(
        outcome,
        ShareOutcome::Revoked {
            link_id: ended.id.display_id()
        }
    );
    assert_eq!(
        rig.claim(2, &ended, &HolderProof::random()).await,
        refusal(ShareRefusal::Expired)
    );
    assert_eq!(
        rig.claim(1, &kept, &HolderProof::random()).await,
        OK,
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
