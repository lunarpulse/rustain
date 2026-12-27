//! Tests of the pair limit (Story 28.6, unit 5): twenty unique admitted wakes inside a half-open
//! window of 600 s make one hold, and nothing else does. Time is passed in; nothing sleeps.

use std::time::{Duration, Instant};

use super::{LIMIT, WINDOW, WakeWindow};
use crate::adapters::shared_room::object::{EntryHash, FeedKey, Hash32};
use crate::adapters::shared_room::tests::signer;

fn feed(seed: u8) -> FeedKey {
    FeedKey {
        author: signer(seed).identity().peer_id.clone(),
        membership: Hash32::of(&[seed]),
    }
}

fn naming(n: usize) -> EntryHash {
    EntryHash::from_hash(Hash32::of(&n.to_be_bytes()))
}

fn at(start: Instant, secs: u64) -> Instant {
    start + Duration::from_secs(secs)
}

#[test]
fn the_twentieth_unique_wake_inside_the_window_is_the_one_that_holds() {
    let (waker, target) = (feed(1), feed(2));
    let start = Instant::now();
    let mut window = WakeWindow::default();
    for n in 0..LIMIT - 1 {
        assert!(!window.admitted(&waker, &target, naming(n), at(start, n as u64)));
    }
    assert!(window.admitted(&waker, &target, naming(LIMIT), at(start, 30)));
    assert!(window.held(&waker, &target));
    assert!(
        !window.admitted(&waker, &target, naming(LIMIT + 1), at(start, 31)),
        "a held pair counts nothing and holds once"
    );
}

#[test]
fn a_repeated_naming_counts_once_and_another_target_is_not_held() {
    let (waker, target, other) = (feed(1), feed(2), feed(3));
    let start = Instant::now();
    let mut window = WakeWindow::default();
    for n in 0..LIMIT * 2 {
        assert!(!window.admitted(&waker, &target, naming(0), at(start, n as u64)));
    }
    for n in 0..LIMIT - 1 {
        assert!(!window.admitted(&waker, &other, naming(n), at(start, n as u64)));
    }
    assert!(!window.held(&waker, &target));
    assert!(!window.held(&waker, &feed(9)));
}

#[test]
fn the_window_is_half_open_at_exactly_six_hundred_seconds() {
    let (waker, target) = (feed(1), feed(2));
    let start = Instant::now();
    let mut window = WakeWindow::default();
    for n in 0..LIMIT - 1 {
        assert!(!window.admitted(&waker, &target, naming(n), start));
    }
    // The first nineteen were all made at `start`: exactly one window later they are out.
    assert!(!window.admitted(&waker, &target, naming(100), start + WINDOW));
    let mut window = WakeWindow::default();
    for n in 0..LIMIT - 1 {
        assert!(!window.admitted(&waker, &target, naming(n), start));
    }
    assert!(window.admitted(
        &waker,
        &target,
        naming(100),
        start + WINDOW - Duration::from_nanos(1)
    ));
}

#[test]
fn progress_of_the_waker_restarts_the_series_and_another_member_s_does_not() {
    let (waker, target) = (feed(1), feed(2));
    let start = Instant::now();
    let mut window = WakeWindow::default();
    for n in 0..LIMIT - 1 {
        window.admitted(&waker, &target, naming(n), at(start, n as u64));
    }
    window.progressed(&feed(7).author);
    assert!(
        window.admitted(&waker, &target, naming(500), at(start, 40)),
        "somebody else's progress is no progress of the waker"
    );
    let mut window = WakeWindow::default();
    for n in 0..LIMIT - 1 {
        window.admitted(&waker, &target, naming(n), at(start, n as u64));
    }
    window.progressed(&waker.author);
    assert!(!window.admitted(&waker, &target, naming(500), at(start, 40)));
}

#[test]
fn a_release_starts_a_fresh_series_and_never_re_holds_on_the_old_evidence() {
    let (waker, target) = (feed(1), feed(2));
    let start = Instant::now();
    let mut window = WakeWindow::default();
    for n in 0..LIMIT {
        window.admitted(&waker, &target, naming(n), at(start, n as u64));
    }
    assert!(window.held(&waker, &target));
    let pair = [(waker.clone(), target.clone())];
    window.settle(&[]);
    assert!(
        window.held(&waker, &target),
        "a hold not seen yet is not ended"
    );
    window.settle(&pair);
    window.settle(&[]);
    assert!(
        !window.held(&waker, &target),
        "it stood, and it does not now"
    );
    assert!(
        !window.admitted(&waker, &target, naming(1), at(start, 50)),
        "the first wake after a release is the first of a new series"
    );
}
