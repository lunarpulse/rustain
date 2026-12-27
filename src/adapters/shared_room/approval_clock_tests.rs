//! Tests of the host's approval clocks (Story 28.5, unit F2): the deadlock rule over a real
//! projection, the clock's own arithmetic, and the store's observation of every accepted
//! transition, also inside one catch-up batch, on injected monotonic time.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::approval_clock::{DEADLOCK_AFTER, DeadlockClock, Now, WaitClocks, all_taken_wait};
use super::fold_approval_tests::{World7, clear, wait};
use super::item_tests::{by_agent, by_operator, item_body, take_body};
use super::object::{EntryHash, Hash32, VerifiedEntry};
use super::object_approval::WaitClass;
use super::profile::Kind;
use super::store::RoomStore;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn the_deadlock_clock_starts_on_true_and_only_false_resets_it() {
    let base = Instant::now();
    let mut clock = DeadlockClock::default();
    assert!(!clock.eligible_at(base + secs(10_000)), "never started");
    clock.observe(base, true);
    clock.observe(base + secs(900), true);
    assert!(!clock.eligible_at(base + secs(1_799)));
    assert!(clock.eligible_at(base + DEADLOCK_AFTER));
    assert_eq!(clock.boundary(), Some(base + DEADLOCK_AFTER));
    assert_eq!(clock.held(base + secs(900)), Some(secs(900)));

    clock.observe(base + secs(1_799), false);
    assert_eq!(clock.held(base + secs(1_799)), None);
    clock.observe(base + secs(1_799), true);
    assert!(!clock.eligible_at(base + secs(1_800)), "restarted at 1,799");
    assert!(clock.eligible_at(base + secs(1_799) + DEADLOCK_AFTER));
}

#[test]
fn each_wait_keeps_its_own_first_instant_until_it_is_gone() {
    let base = Instant::now();
    let one = EntryHash::from_hash(Hash32::of(b"one"));
    let two = EntryHash::from_hash(Hash32::of(b"two"));
    let mut clocks = WaitClocks::default();
    clocks.observe(base, &BTreeSet::from([one]));
    clocks.observe(base + secs(100), &BTreeSet::from([one, two]));
    assert_eq!(clocks.first_seen(&one), Some(base));
    assert_eq!(clocks.first_seen(&two), Some(base + secs(100)));
    assert_eq!(clocks.age(&one, base + secs(300)), Some(secs(300)));
    clocks.observe(base + secs(200), &BTreeSet::from([two]));
    assert_eq!(clocks.first_seen(&one), None, "a cleared wait is forgotten");
    assert_eq!(clocks.first_seen(&two), Some(base + secs(100)));
}

fn taken(w: &mut World7) -> (VerifiedEntry, VerifiedEntry) {
    let item = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Parser"));
    let take = by_agent(&mut w.mina, &[&item], Kind::Take, take_body(&item));
    (item, take)
}

#[test]
fn an_empty_room_and_an_open_item_are_never_a_deadlock() {
    let mut w = World7::new();
    assert!(!all_taken_wait(&w.project(&[])));
    let item = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Parser"));
    let held = wait(&mut w.mina, "r1", WaitClass::Ordinary);
    assert!(
        !all_taken_wait(&w.project(&[&item, &held])),
        "a wait with nothing taken blocks nobody"
    );
}

#[test]
fn one_wait_covers_every_item_its_holder_has_and_a_clear_ends_it() {
    let mut w = World7::new();
    let (x, take_x) = taken(&mut w);
    let y = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Lexer"));
    let take_y = by_agent(&mut w.mina, &[&y], Kind::Take, take_body(&y));
    let without = w.project(&[&x, &take_x, &y, &take_y]);
    assert!(
        !all_taken_wait(&without),
        "the holder waits for nothing yet"
    );
    let held = wait(&mut w.mina, "r1", WaitClass::Elevated);
    let with = w.project(&[&x, &take_x, &y, &take_y, &held]);
    assert!(
        all_taken_wait(&with),
        "any class counts, once for both items"
    );
    let done = clear(&mut w.mina, &[], &held);
    let cleared = w.project(&[&x, &take_x, &y, &take_y, &held, &done]);
    assert!(!all_taken_wait(&cleared));
}

#[test]
fn every_holder_must_wait_not_just_one() {
    let mut w = World7::new();
    let (x, take_x) = taken(&mut w);
    let docs = by_operator(&mut w.kira, &[], Kind::Item, item_body("docs", "Guide"));
    let take_docs = by_agent(&mut w.joon, &[&docs], Kind::Take, take_body(&docs));
    let mina_waits = wait(&mut w.mina, "r1", WaitClass::Ordinary);
    let only_mina = w.project(&[&x, &take_x, &docs, &take_docs, &mina_waits]);
    assert!(!all_taken_wait(&only_mina), "Joon is working");
    let joon_waits = wait(&mut w.joon, "r2", WaitClass::Consent);
    let both = w.project(&[&x, &take_x, &docs, &take_docs, &mina_waits, &joon_waits]);
    assert!(all_taken_wait(&both));
}

struct Time {
    base: Instant,
    offset: Arc<AtomicU64>,
}

impl Time {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            offset: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now(&self) -> Now {
        let (base, offset) = (self.base, Arc::clone(&self.offset));
        Arc::new(move || base + Duration::from_secs(offset.load(Ordering::SeqCst)))
    }

    fn set(&self, seconds: u64) {
        self.offset.store(seconds, Ordering::SeqCst);
    }

    fn at(&self, seconds: u64) -> Instant {
        self.base + secs(seconds)
    }
}

/// A store in `dir` holding the room, Mina's taken item and her first wait.
struct Stuck {
    dir: tempfile::TempDir,
    room: super::object::RoomId,
    store: RoomStore,
    time: Time,
    /// A clear of the first wait and a second wait, written after it.
    clear: VerifiedEntry,
    again: VerifiedEntry,
}

fn stuck() -> Stuck {
    let mut w = World7::new();
    let (x, take) = taken(&mut w);
    let first = wait(&mut w.mina, "r1", WaitClass::Ordinary);
    let clear = clear(&mut w.mina, &[], &first);
    let again = wait(&mut w.mina, "r2", WaitClass::Ordinary);
    let dir = tempfile::tempdir().expect("dir");
    let room = RoomStore::create(dir.path(), "session-kira", &w.genesis).expect("room creates");
    let time = Time::new();
    let mut store = RoomStore::open_clocked(dir.path(), &room, time.now()).expect("opens");
    for entry in w.base.iter().chain([&x, &take, &first]) {
        store.ingest(entry.clone()).expect("stored");
    }
    Stuck {
        dir,
        room,
        store,
        time,
        clear,
        again,
    }
}

#[test]
fn a_break_and_restore_inside_one_batch_restarts_the_clock() {
    let mut s = stuck();
    assert!(!s.store.deadlock_eligible_at(s.time.at(1_799)));
    s.time.set(1_799);
    // The wait is cleared and another one written in one page: the final state is the same
    // as before, and the room still was not stuck for a moment in between.
    s.store
        .ingest_batch(&[s.clear.clone(), s.again.clone()])
        .expect("the page is stored");
    assert!(
        !s.store.deadlock_eligible_at(s.time.at(1_800)),
        "the break at 1,799 s restarted the clock"
    );
    assert!(
        !s.store
            .deadlock_eligible_at(s.time.at(1_799) + DEADLOCK_AFTER - secs(1))
    );
    assert!(
        s.store
            .deadlock_eligible_at(s.time.at(1_799) + DEADLOCK_AFTER)
    );
}

#[test]
fn an_unbroken_condition_is_eligible_at_1800_seconds_and_not_before() {
    let s = stuck();
    assert!(!s.store.deadlock_eligible_at(s.time.at(1_799)));
    assert!(s.store.deadlock_eligible_at(s.time.at(1_800)));
    assert_eq!(s.store.approval_boundary(), Some(s.time.at(1_800)));
    s.time.set(1_800);
    assert_eq!(
        s.store.approval_boundary(),
        None,
        "nothing more to schedule once it is eligible"
    );
}

#[test]
fn a_restart_loses_the_elapsed_time() {
    let s = stuck();
    s.time.set(5_000);
    assert!(s.store.deadlock_eligible_at(s.time.at(5_000)));
    let (dir, room, time) = (s.dir, s.room, s.time);
    drop(s.store);
    let reopened = RoomStore::open_clocked(dir.path(), &room, time.now()).expect("reopens");
    assert!(
        !reopened.deadlock_eligible_at(time.at(5_000) + secs(1_799)),
        "the clock starts again"
    );
    assert!(reopened.deadlock_eligible_at(time.at(5_000) + DEADLOCK_AFTER));
}

#[test]
fn a_room_of_an_older_profile_has_no_clock() {
    let dir = tempfile::tempdir().expect("dir");
    let w = World7::at(6);
    let room = RoomStore::create(dir.path(), "session-kira", &w.genesis).expect("room creates");
    let time = Time::new();
    let store = RoomStore::open_clocked(dir.path(), &room, time.now()).expect("opens");
    assert!(!store.deadlock_eligible_at(time.at(100_000)));
    assert_eq!(store.approval_boundary(), None);
}
