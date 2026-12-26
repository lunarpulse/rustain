//! The issuer's rules, driven through its public operations with a world and a clock the test
//! steers. Each test names the rule whose removal turns it red.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use crate::adapters::share::grant::Role;

const BOOT: [u8; 16] = [7; 16];

fn tick(seconds: u64) -> Tick {
    Tick::at(BOOT, seconds * 1_000_000_000)
}

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

struct World {
    lease: AtomicU64,
    session: Mutex<SessionIncarnation>,
    pairings: Mutex<HashMap<PeerId, GrantId>>,
    lease_ok: AtomicBool,
}

impl IssuerWorld for World {
    fn lease_live(&self, generation: u64) -> bool {
        self.lease_ok.load(Ordering::SeqCst) && self.lease.load(Ordering::SeqCst) == generation
    }
    fn session(&self) -> SessionIncarnation {
        *self.session.lock()
    }
    fn pairing(&self, peer: &PeerId) -> Option<GrantId> {
        self.pairings.lock().get(peer).cloned()
    }
}

const WRITER: u64 = 4;

fn world() -> Arc<World> {
    let world = Arc::new(World {
        lease: AtomicU64::new(WRITER),
        session: Mutex::new(SessionIncarnation::from_bytes([1; 16])),
        pairings: Mutex::new(HashMap::new()),
        lease_ok: AtomicBool::new(true),
    });
    for n in [1, 2] {
        world
            .pairings
            .lock()
            .insert(peer(n), GrantId::parse(format!("g{n}")).unwrap());
    }
    world
}

fn issuer(world: &Arc<World>) -> Issuer {
    let roles = RoleSet::EMPTY.with(Role::View).with(Role::Control);
    Issuer::new(peer(9), roles, world.clone())
}

fn request(audience: u8, role: Role) -> MintRequest {
    MintRequest {
        role,
        options: GrantOptions::default(),
        audience: peer(audience),
        lease_generation: WRITER,
    }
}

fn claim_body(minted: &Minted, proof: &HolderProof) -> ClaimBody {
    ClaimBody {
        link: minted.id,
        secret: minted.link.secret().clone(),
        proof: proof.clone(),
    }
}

fn accepted(decision: ClaimDecision) -> Admitted {
    match decision {
        ClaimDecision::Accepted(admitted) => admitted,
        ClaimDecision::Refused(why) => panic!("refused: {why:?}"),
    }
}

fn refused(decision: ClaimDecision) -> ShareRefusal {
    match decision {
        ClaimDecision::Refused(why) => why,
        ClaimDecision::Accepted(_) => panic!("accepted"),
    }
}

#[test]
fn a_link_claimed_from_another_paired_key_is_refused_before_a_snapshot() {
    let world = world();
    let mut issuer = issuer(&world);
    let minted = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let proof = HolderProof::random();

    // A second paired host holding the stolen link text is not the audience, and its attempt
    // does not burn the link.
    let thief = issuer.claim(&peer(2), &claim_body(&minted, &proof), tick(1));
    assert_eq!(refused(thief), ShareRefusal::NotAudience);
    let admitted = accepted(issuer.claim(&peer(1), &claim_body(&minted, &proof), tick(2)));
    assert_eq!((admitted.role, admitted.generation), (Role::View, 0));

    // The right sender with a wrong secret is refused too, and burns nothing.
    let other = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let mut wrong = claim_body(&other, &proof);
    wrong.secret = LinkSecret::random();
    assert_eq!(
        refused(issuer.claim(&peer(1), &wrong, tick(1))),
        ShareRefusal::NotAudience
    );
    accepted(issuer.claim(&peer(1), &claim_body(&other, &proof), tick(2)));
}

#[test]
fn two_holders_racing_yield_one_active_holder() {
    let world = world();
    let issuer = Arc::new(Mutex::new(issuer(&world)));
    let minted = issuer
        .lock()
        .mint(request(1, Role::Control), tick(0))
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let attempts: Vec<_> = (0..2)
        .map(|_| {
            let (issuer, barrier) = (issuer.clone(), barrier.clone());
            let body = claim_body(&minted, &HolderProof::random());
            std::thread::spawn(move || {
                barrier.wait();
                issuer.lock().claim(&peer(1), &body, tick(1))
            })
        })
        .collect();
    let results: Vec<_> = attempts.into_iter().map(|t| t.join().unwrap()).collect();
    let won = results
        .iter()
        .filter(|r| matches!(r, ClaimDecision::Accepted(_)))
        .count();
    assert_eq!(won, 1, "{results:?}");
    assert!(results.contains(&ClaimDecision::Refused(ShareRefusal::Expired)));
}

#[test]
fn claim_at_600s_is_refused_and_one_tick_before_succeeds_and_resume_survives() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();

    let late = issuer.mint(request(1, Role::View), tick(100)).unwrap();
    let at_deadline = refused(issuer.claim(&peer(1), &claim_body(&late, &proof), tick(700)));
    assert_eq!(at_deadline, ShareRefusal::Expired);

    let early = issuer.mint(request(1, Role::View), tick(100)).unwrap();
    let just_before = Tick::at(BOOT, 700 * 1_000_000_000 - 1);
    accepted(issuer.claim(&peer(1), &claim_body(&early, &proof), just_before));

    // The window bounds the claim only: a bound holder resumes long after it.
    let resume = ResumeBody {
        link: early.id,
        proof: proof.clone(),
        generation: 1,
        cursor: crate::adapters::share::wire::Cursor {
            snapshot: 0,
            seq: 0,
        },
    };
    assert_eq!(accepted(issuer.resume(&peer(1), &resume)).generation, 1);

    // Another boot's reading, or no clock at all, is never inside a window.
    let other_boot = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let foreign = Tick::at([8; 16], 1);
    assert_eq!(
        refused(issuer.claim(&peer(1), &claim_body(&other_boot, &proof), foreign)),
        ShareRefusal::Expired
    );
    assert_eq!(
        issuer
            .mint(request(1, Role::View), Tick::clockless())
            .unwrap_err(),
        MintRefusal::ClockUnavailable
    );
}

#[test]
fn revoking_one_link_leaves_the_other_and_a_revoked_peer_is_refused_next_frame() {
    let world = world();
    let mut issuer = issuer(&world);
    let (a, b) = (HolderProof::random(), HolderProof::random());
    let first = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let second = issuer.mint(request(2, Role::Control), tick(0)).unwrap();
    accepted(issuer.claim(&peer(1), &claim_body(&first, &a), tick(1)));
    accepted(issuer.claim(&peer(2), &claim_body(&second, &b), tick(1)));

    let ended = issuer.revoke(&first.id).unwrap();
    assert_eq!((ended.why, ended.claimed), (EndReason::LinkRevoked, true));
    assert_eq!(
        issuer.check(&peer(1), &first.id, &a, 0).unwrap_err(),
        ShareRefusal::Expired
    );
    assert!(issuer.check(&peer(2), &second.id, &b, 0).is_ok());
    assert!(
        issuer.revoke(&first.id).is_none(),
        "ending twice does nothing"
    );

    // The pairing of peer 2 is revoked: its very next frame is refused, and the grant is gone.
    world.pairings.lock().remove(&peer(2));
    assert_eq!(
        issuer.check(&peer(2), &second.id, &b, 0).unwrap_err(),
        ShareRefusal::Fenced
    );
    assert!(issuer.list(tick(2)).is_empty());
}

#[test]
fn every_anchor_of_the_fence_ends_the_grant_and_a_claim_after_it_is_refused() {
    for lose in 1..3 {
        let world = world();
        let mut issuer = issuer(&world);
        let minted = issuer.mint(request(1, Role::View), tick(0)).unwrap();
        match lose {
            1 => *world.session.lock() = SessionIncarnation::from_bytes([2; 16]),
            _ => {
                world
                    .pairings
                    .lock()
                    .insert(peer(1), GrantId::parse("g3").unwrap());
            }
        }
        let body = claim_body(&minted, &HolderProof::random());
        let decision = issuer.claim(&peer(1), &body, tick(1));
        assert!(
            matches!(decision, ClaimDecision::Refused(_)),
            "anchor {lose}"
        );
        assert!(issuer.list(tick(1)).is_empty(), "anchor {lose}");
    }
}

#[test]
fn closing_the_terminal_that_minted_a_link_does_not_end_it() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let waiting = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let held = issuer.mint(request(2, Role::Control), tick(0)).unwrap();
    accepted(issuer.claim(&peer(2), &claim_body(&held, &proof), tick(1)));

    // The writer connection that minted them is gone.
    world.lease_ok.store(false, Ordering::SeqCst);

    assert!(issuer.check(&peer(2), &held.id, &proof, 0).is_ok());
    accepted(issuer.claim(
        &peer(1),
        &claim_body(&waiting, &HolderProof::random()),
        tick(2),
    ));
    assert!(issuer.take_ended().is_empty());
    // A new link needs a writer that is one now.
    assert_eq!(
        issuer.mint(request(1, Role::View), tick(3)).unwrap_err(),
        MintRefusal::NotWriter
    );
}

#[test]
fn a_grant_swept_on_the_way_is_handed_on_with_its_reason() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let held = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let waiting = issuer.mint(request(2, Role::View), tick(0)).unwrap();
    accepted(issuer.claim(&peer(1), &claim_body(&held, &proof), tick(1)));

    world.pairings.lock().remove(&peer(1));
    *world.session.lock() = SessionIncarnation::from_bytes([5; 16]);
    // Any operation sweeps first; here a list does, and says nothing about it.
    assert!(issuer.list(tick(2)).is_empty());

    let ended = issuer.take_ended();
    assert_eq!(ended.len(), 2);
    let of = |link: LinkId| ended.iter().find(|e| e.link == link).unwrap();
    assert_eq!(
        (of(held.id).why, of(held.id).claimed),
        (EndReason::SessionEnded, true)
    );
    assert!(!of(waiting.id).claimed);
    assert_eq!(of(held.id).audience, peer(1));
    assert!(issuer.take_ended().is_empty(), "handed on once");

    // A holder whose fence goes between two of its own frames is told `fenced`, and handed on.
    *world.session.lock() = SessionIncarnation::from_bytes([1; 16]);
    let again = issuer.mint(request(1, Role::View), tick(3));
    assert_eq!(
        again.unwrap_err(),
        MintRefusal::NotPaired,
        "its pairing is gone too"
    );
    world
        .pairings
        .lock()
        .insert(peer(1), GrantId::parse("g1").unwrap());
    let live = issuer.mint(request(1, Role::View), tick(3)).unwrap();
    accepted(issuer.claim(&peer(1), &claim_body(&live, &proof), tick(4)));
    world.pairings.lock().remove(&peer(1));
    assert_eq!(
        issuer.check(&peer(1), &live.id, &proof, 0).unwrap_err(),
        ShareRefusal::Fenced
    );
    let ended = issuer.take_ended();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].why, EndReason::PeerRevoked);
}

#[test]
fn the_list_keeps_the_time_a_link_was_made() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let minted = issuer.mint(request(1, Role::View), tick(10)).unwrap();
    assert_eq!(issuer.list(tick(40))[0].age, Duration::from_secs(30));
    // Claiming does not reset it: the age is since the mint, not the claim.
    accepted(issuer.claim(&peer(1), &claim_body(&minted, &proof), tick(50)));
    let row = issuer.list(tick(100)).remove(0);
    assert_eq!(
        (row.state, row.age),
        (RowState::Held, Duration::from_secs(90))
    );
}

#[test]
fn fence_all_ends_claimed_and_unclaimed_grants_and_resume_after_it_is_refused() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let held = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let waiting = issuer.mint(request(2, Role::View), tick(0)).unwrap();
    accepted(issuer.claim(&peer(1), &claim_body(&held, &proof), tick(1)));

    let ended = issuer.fence_all(FenceReason::SessionEnded);
    assert_eq!(ended.len(), 2);
    assert!(ended.iter().all(|e| e.why == EndReason::SessionEnded));
    assert_eq!(ended.iter().filter(|e| e.claimed).count(), 1);

    let resume = ResumeBody {
        link: held.id,
        proof,
        generation: 1,
        cursor: crate::adapters::share::wire::Cursor {
            snapshot: 0,
            seq: 0,
        },
    };
    assert_eq!(
        refused(issuer.resume(&peer(1), &resume)),
        ShareRefusal::Expired
    );
    let late = claim_body(&waiting, &HolderProof::random());
    assert_eq!(
        refused(issuer.claim(&peer(2), &late, tick(2))),
        ShareRefusal::Expired
    );
}

#[test]
fn a_used_link_cannot_be_claimed_again_and_resume_needs_the_proof_and_a_newer_connection() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let minted = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    accepted(issuer.claim(&peer(1), &claim_body(&minted, &proof), tick(1)));
    let again = claim_body(&minted, &HolderProof::random());
    assert_eq!(
        refused(issuer.claim(&peer(1), &again, tick(2))),
        ShareRefusal::Expired
    );

    let resume = |generation, proof: &HolderProof, link| ResumeBody {
        link,
        proof: proof.clone(),
        generation,
        cursor: crate::adapters::share::wire::Cursor {
            snapshot: 0,
            seq: 0,
        },
    };
    let wrong = resume(5, &HolderProof::random(), minted.id);
    assert_eq!(
        refused(issuer.resume(&peer(1), &wrong)),
        ShareRefusal::NotAudience
    );
    let foreign = resume(5, &proof, minted.id);
    assert_eq!(
        refused(issuer.resume(&peer(2), &foreign)),
        ShareRefusal::NotAudience
    );
    assert_eq!(
        accepted(issuer.resume(&peer(1), &resume(5, &proof, minted.id))).generation,
        5
    );
    // The older connection is superseded, and so is a repeat of the current one.
    assert_eq!(
        refused(issuer.resume(&peer(1), &resume(3, &proof, minted.id))),
        ShareRefusal::Superseded
    );
    assert_eq!(
        refused(issuer.resume(&peer(1), &resume(5, &proof, minted.id))),
        ShareRefusal::Superseded
    );
    assert_eq!(
        issuer.check(&peer(1), &minted.id, &proof, 3).unwrap_err(),
        ShareRefusal::Superseded
    );
    assert!(issuer.check(&peer(1), &minted.id, &proof, 5).is_ok());
}

#[test]
fn a_mint_is_refused_for_every_reason_and_at_most_32_grants_are_held() {
    let world = world();
    let mut issuer = issuer(&world);
    let mut dialogs_on_view = request(1, Role::View);
    dialogs_on_view.options.dialogs = true;
    assert_eq!(
        issuer.mint(dialogs_on_view, tick(0)).unwrap_err(),
        MintRefusal::DialogsNeedControl
    );
    let mut control_dialogs = request(1, Role::Control);
    control_dialogs.options.dialogs = true;
    assert!(issuer.mint(control_dialogs, tick(0)).is_ok());
    assert_eq!(
        issuer.mint(request(3, Role::View), tick(0)).unwrap_err(),
        MintRefusal::NotPaired
    );
    let mut stale = request(1, Role::View);
    stale.lease_generation = WRITER + 1;
    assert_eq!(
        issuer.mint(stale, tick(0)).unwrap_err(),
        MintRefusal::NotWriter
    );

    // Nothing is switched on in production until a slice flips its role.
    let mut off = Issuer::new(peer(9), RoleSet::EMPTY, world.clone());
    assert_eq!(
        off.mint(request(1, Role::View), tick(0)).unwrap_err(),
        MintRefusal::RoleOff
    );

    for _ in 0..(MAX_GRANTS - 1) {
        issuer.mint(request(1, Role::View), tick(0)).unwrap();
    }
    assert_eq!(
        issuer.mint(request(1, Role::View), tick(0)).unwrap_err(),
        MintRefusal::TooMany
    );
    // An unclaimed grant past its window frees its place.
    assert!(issuer.mint(request(1, Role::View), tick(601)).is_ok());
}

#[test]
fn the_list_shows_state_and_time_left_and_never_a_secret() {
    let world = world();
    let mut issuer = issuer(&world);
    let proof = HolderProof::random();
    let waiting = issuer.mint(request(1, Role::View), tick(0)).unwrap();
    let held = issuer.mint(request(2, Role::Control), tick(0)).unwrap();
    accepted(issuer.claim(&peer(2), &claim_body(&held, &proof), tick(10)));
    let rows = issuer.list(tick(100));
    assert_eq!(rows.len(), 2);
    let row = |id: LinkId| rows.iter().find(|r| r.link == id).unwrap();
    assert_eq!(
        row(waiting.id).state,
        RowState::Waiting {
            left: std::time::Duration::from_secs(500)
        }
    );
    assert_eq!(row(held.id).state, RowState::Held);
    assert_eq!(
        (row(held.id).role, row(held.id).audience.clone()),
        (Role::Control, peer(2))
    );
    let text = format!("{rows:?}");
    let encoded = waiting.link.encode();
    let secret = encoded.rsplit('.').next().unwrap();
    assert!(!text.contains(secret), "the list carries no secret");
}
