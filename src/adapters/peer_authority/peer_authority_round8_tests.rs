//! Story 26.2, round 7 (R8a, owner decision 40=A): the witnesses of the cross-process
//! decision fence. Real files, the real `p2p.json.lock`, and a **second process** (this
//! test binary re-run on one scenario) performing the revoke, the replacement and the
//! first ceremony through the shipped journal API.
//!
//! The pause points are test-build hooks inside the decision itself (`peer_authority::trace`):
//! one before the decision takes the lock, one after it released it.

use super::round6_tests::{Fx, RELAY, id, key_bytes, peer};
use super::*;
use crate::adapters::peer_authority::p2p_config::dir_sync_fault;
use crate::adapters::peer_authority::{self as authority, Component, Standing, trace};
use crate::domain::services::peer_dial::PeerDialVerdict;

pub(crate) const OTHER_RELAY: &str = "https://relay.other.example/";

/// Run `scenario` against `ws` in a **separate process** (this test binary, filtered to
/// [`process_scenario`]) and require it to have finished its work.
pub(crate) fn run_scenario(ws: &Path, scenario: &str) {
    let helper = format!(
        "{}::process_scenario",
        module_path!().split_once("::").expect("crate prefix").1
    );
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", &helper, "--nocapture"])
        .env("RUSTAIN_R8_SCENARIO", scenario)
        .env("RUSTAIN_R8_WORKSPACE", ws)
        .env("RUSTAIN_R8_ALIAS", "srv")
        .output()
        .expect("run the scenario process");
    assert!(
        output.status.success(),
        "scenario {scenario} failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        ws.join(format!(".r8-done-{scenario}")).is_file(),
        "scenario {scenario} did not reach its end"
    );
}

/// [`run_scenario`] without waiting: the process is started and returned.
fn spawn_scenario(ws: &Path, scenario: &str) -> std::process::Child {
    let helper = format!(
        "{}::process_scenario",
        module_path!().split_once("::").expect("crate prefix").1
    );
    std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", &helper, "--nocapture"])
        .env("RUSTAIN_R8_SCENARIO", scenario)
        .env("RUSTAIN_R8_WORKSPACE", ws)
        .env("RUSTAIN_R8_ALIAS", "srv")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the scenario process")
}

fn scenario_var(name: &str) -> Option<String> {
    std::env::var(name).ok() // CONFORMANCE_EXCEPTION: test-only selector read by the scenario process
}

/// The other process. A plain run of the suite finds no scenario in its environment and
/// returns at once.
#[test]
fn process_scenario() {
    let (Some(scenario), Some(ws)) = (
        scenario_var("RUSTAIN_R8_SCENARIO"),
        scenario_var("RUSTAIN_R8_WORKSPACE"),
    ) else {
        return;
    };
    let ws = PathBuf::from(ws);
    let journal = PairJournal::for_workspace(&ws);
    match scenario.as_str() {
        "revoke" => {
            journal.revoke("srv").expect("revoke");
        }
        "first-ceremony" => {
            journal
                .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
                .expect("pending");
            journal.commit(&id(1)).expect("commit");
        }
        "race-ceremony" => {
            // The ceremony of a race: either of its two transactions may lose to the revoke,
            // and then it ends having granted nothing; that is a legitimate outcome here.
            let _ =
                journal.begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()));
            let _ = journal.commit(&id(1));
        }
        "replace" => {
            journal
                .begin_pending_routed(id(2), "srv", key_bytes(3), Some(OTHER_RELAY.to_owned()))
                .expect("pending");
            journal.commit(&id(2)).expect("commit");
        }
        "rewrite-route" => {
            // An equal-bytes rewrite of the saved route under `RUSTAIN_R8_ALIAS` (always
            // `srv`): a new revision (R1), the same address.
            let alias = scenario_var("RUSTAIN_R8_ALIAS").expect("alias");
            let config = crate::infrastructure::paths::workspace_p2p_config_path(&ws);
            let reach = crate::infrastructure::paths::workspace_p2p_reach_path(&ws);
            let P2pConfigState::Present(peers) = authority::roster(&ws) else {
                panic!("a roster");
            };
            let key = peers
                .iter()
                .find(|entry| entry.id == alias)
                .and_then(|entry| entry.pinned_identity())
                .expect("a pin");
            let crate::domain::models::PeerReachState::Present(store) =
                authority::saved_routes(&ws)
            else {
                panic!("a route");
            };
            let entry = store.peer(&alias).expect("an entry");
            crate::adapters::peer_authority::p2p_reach::record_peer_reach(
                &reach,
                &config,
                &alias,
                &key,
                &entry.address,
                entry.captured_at + 1,
            )
            .expect("rewrite");
        }
        other => panic!("unknown scenario {other}"),
    }
    std::fs::write(ws.join(format!(".r8-done-{scenario}")), "").expect("marker");
}

/// Hold the next decision on `ws` at its pause point until released: `reached` fires when
/// the decision is parked there, `release` lets it go.
struct Pause {
    reached: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl Pause {
    fn wait_until_parked(&self) {
        self.reached
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the decision reached its pause point");
    }

    fn release(&self) {
        self.release.send(()).expect("release");
    }
}

fn pause_before_lock(ws: &Path) -> Pause {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    trace::before_lock(ws, move || {
        reached_tx.send(()).expect("signal");
        release_rx
            .lock()
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("released");
    });
    Pause { reached, release }
}

fn pause_after_decision(ws: &Path) -> Pause {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    trace::after_decision(ws, move || {
        reached_tx.send(()).expect("signal");
        release_rx
            .lock()
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("released");
    });
    Pause { reached, release }
}

/// A committed pairing `srv` with peer 3, and the operator's own `mine` (peer 4).
fn paired() -> Fx {
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    assert_eq!(
        fx.journal.commit(&id(1)).expect("commit"),
        GrantState::Committed
    );
    assert!(fx.admitted(3), "premise: the pairing admits");
    fx
}

// ── W8: the decision is a fresh lock-held join, nothing else ────────────────────────

/// Every decision takes the roster lock once and reads the three files once, whatever came
/// before, with the durability barrier (a real directory sync) taken whenever any authority
/// file exists (a roster alone included). No decision is served from an earlier one: the
/// count of locks and joins grows with the count of decisions.
#[test]
fn every_decision_is_one_lock_and_one_fresh_join_with_the_barrier_when_a_ledger_exists() {
    // A workspace that never paired: the operator's pin only.
    let ordinary = Fx::new();
    ordinary.independent("mine", 4);
    let before = trace::counts(ordinary.ws());
    let syncs_before = dir_sync_fault::attempts(&ordinary.rustain());
    for _ in 0..25 {
        assert!(ordinary.admitted(4));
    }
    let after = trace::counts(ordinary.ws());
    assert_eq!(after.decisions - before.decisions, 25);
    assert_eq!(after.locks - before.locks, 25, "one lock per decision");
    assert_eq!(
        after.joins - before.joins,
        25,
        "one fresh join per decision"
    );
    assert_eq!(
        dir_sync_fault::attempts(&ordinary.rustain()) - syncs_before,
        25,
        "a roster is an authority file too: every decision on it takes the barrier"
    );

    // A workspace that paired: the same, plus the barrier on every decision.
    let fx = paired();
    let before = trace::counts(fx.ws());
    let syncs = dir_sync_fault::attempts(&fx.rustain());
    assert!(fx.admitted(3));
    let one = dir_sync_fault::attempts(&fx.rustain()) - syncs;
    assert!(one >= 1, "a decision confirmed no barrier");
    for _ in 0..25 {
        assert!(fx.admitted(3));
    }
    let after = trace::counts(fx.ws());
    assert_eq!(after.locks - before.locks, 26);
    assert_eq!(after.joins - before.joins, 26);
    assert_eq!(
        dir_sync_fault::attempts(&fx.rustain()) - syncs,
        26 * one,
        "the barrier was not taken by every decision"
    );
}

/// A barrier that cannot be taken denies a ceremony's peer and never serves an earlier
/// answer; the operator's own pin stays usable; the barrier taken again restores exactly the
/// joined state (the restart-and-retry shape: nothing was kept).
#[test]
fn a_decision_whose_barrier_fails_denies_the_ceremony_and_a_retry_admits_again() {
    let fx = paired();
    assert!(fx.admitted(3) && fx.admitted(4));
    dir_sync_fault::inject(&fx.rustain(), None);
    assert!(
        matches!(&authority::standing(fx.ws(), &peer(3)),
            Standing::Unknown(why) if why.component == Component::Barrier),
        "{:?}",
        authority::standing(fx.ws(), &peer(3))
    );
    assert!(
        !fx.admitted(3),
        "an earlier answer was served over a failed barrier"
    );
    assert!(
        !fx.admitted(4),
        "the operator's own pin was admitted over a failed barrier: its roster rename may \
         not be durable either"
    );
    dir_sync_fault::heal(&fx.rustain());
    assert!(fx.admitted(4), "control: the barrier taken again admits it");
    assert!(
        matches!(
            &authority::standing(fx.ws(), &peer(3)),
            Standing::Pairing { .. }
        ),
        "the barrier taken again must restore the join"
    );
}

// ── W8: cross-process before and after the decision ─────────────────────────────────

/// A decision paused **before** it takes the lock, while another process revokes the
/// pairing (and, in a second round, replaces it), is made after the command returned: it
/// sees the command. The first admission is the positive control and also the earlier
/// answer a cache would have served.
#[test]
fn a_decision_paused_before_the_lock_sees_a_revoke_and_a_replacement_made_by_another_process() {
    for scenario in ["revoke", "replace"] {
        let fx = paired();
        assert!(fx.admitted(3), "control: the pairing admits");
        let first = authority::pairing_route_rev(fx.ws(), &peer(3)).expect("route rev");
        let pause = pause_before_lock(fx.ws());
        let ws = fx.ws().to_path_buf();
        let decided = std::thread::spawn(move || {
            (
                authority::admission(&ws, &peer(3)),
                authority::pairing_route_rev(&ws, &peer(3)),
            )
        });
        pause.wait_until_parked();
        run_scenario(fx.ws(), scenario);
        pause.release();
        let (verdict, rev) = decided.join().expect("join");
        match scenario {
            "revoke" => assert!(
                matches!(verdict, PeerDialVerdict::Refuse(_)),
                "a decision begun before the revoke returned admitted after it"
            ),
            _ => {
                // The replacement is the same key on another relay: still a pairing, but
                // never the predecessor's route.
                assert_eq!(verdict, PeerDialVerdict::Admit);
                assert_ne!(
                    rev.as_deref(),
                    Some(first.as_str()),
                    "a decision begun before the replacement returned named its predecessor"
                );
            }
        }
    }
}

/// A frame authorized **before** the revoke returned may still be delivered after it; the
/// very next decision denies. The pause is after the decision released the lock.
#[test]
fn an_already_made_decision_stands_and_the_next_decision_sees_the_revoke() {
    let fx = paired();
    let pause = pause_after_decision(fx.ws());
    let ws = fx.ws().to_path_buf();
    let decided = std::thread::spawn(move || authority::admission(&ws, &peer(3)));
    pause.wait_until_parked();
    run_scenario(fx.ws(), "revoke");
    pause.release();
    assert_eq!(
        decided.join().expect("join"),
        PeerDialVerdict::Admit,
        "a decision made before the command returned is the permitted in-flight delivery"
    );
    assert!(
        matches!(fx.verdict(3), PeerDialVerdict::Refuse(_)),
        "the next decision must observe the revoke"
    );
}

/// Journal creation races a reader that began with no journal: the reader is parked before
/// its lock while **another process** pairs from nothing (journal and route). Its answer
/// is one coherent locked snapshot: the pairing or nothing, never a half-made one (a route
/// with an absent ledger).
#[test]
fn a_decision_that_began_before_the_first_journal_reads_one_coherent_snapshot() {
    let fx = Fx::new();
    assert!(!fx.journal.exists(), "premise: nothing was ever paired");
    let pause = pause_before_lock(fx.ws());
    let ws = fx.ws().to_path_buf();
    let decided = std::thread::spawn(move || authority::standing(&ws, &peer(3)));
    pause.wait_until_parked();
    run_scenario(fx.ws(), "first-ceremony");
    pause.release();
    let standing = decided.join().expect("join");
    assert!(
        matches!(standing, Standing::Pairing { .. }),
        "the first ceremony's route was read with an absent ledger: {standing:?}"
    );
}

// ── W8: first-journal creation and a revoke, in both lock orders ────────────────────

/// R7-262-04: the first ceremony's journal and a revoke by **another process**, in both
/// orders. The intent first: the revoke finds it under the lock, fences it, and the late
/// finalizer, a restart's recovery and every decision after it give nothing. The revoke
/// first (it removes an operator pin and creates the journal with its fence): a ceremony
/// that begins afterwards is a new decision and stands, and the operator's removal held.
#[test]
fn a_first_ceremony_and_a_revoke_by_another_process_in_both_lock_orders_leave_no_authority() {
    // The intent first.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert!(
        fx.journal.exists(),
        "premise: the intent created the journal"
    );
    run_scenario(fx.ws(), "revoke");
    let late = fx.journal.commit(&id(1));
    assert!(
        matches!(
            late,
            Err(JournalError::Ledger(
                LedgerRefusal::Terminal | LedgerRefusal::Superseded
            ))
        ),
        "{late:?}"
    );
    fx.journal.recover().expect("a restart's recovery");
    assert!(
        matches!(fx.verdict(3), PeerDialVerdict::Refuse(_))
            && !authority::is_paired(fx.ws(), "srv")
            && !authority::any_paired(fx.ws()),
        "an older intent restored authority after the revoke returned"
    );

    // The revoke first: it has an operator pin to remove and no journal yet.
    let fx = Fx::new();
    fx.independent("srv", 3);
    assert!(
        !fx.journal.exists(),
        "premise: no journal before the revoke"
    );
    run_scenario(fx.ws(), "revoke");
    assert!(
        !fx.journal.exists(),
        "a workspace that never paired gets no pairing state from a revoke"
    );
    assert!(matches!(fx.verdict(3), PeerDialVerdict::Refuse(_)));
    // A ceremony that began after the revoke is a new decision.
    run_scenario(fx.ws(), "first-ceremony");
    assert!(
        matches!(
            authority::standing(fx.ws(), &peer(3)),
            Standing::Pairing { .. }
        ),
        "a ceremony begun after the revoke was fenced by it"
    );
}

/// R7-262-04, a real overlap: the roster lock is held while a first ceremony and a revoke of
/// the same alias are both started as separate processes and both are **blocked on it** (the
/// kernel's lock table shows two waiters), then it is released and they race for it. Whatever
/// order the kernel picks, the end state is one of the two consistent ones: the revoke won
/// (the operator pin is gone and the ceremony that began after it stands) or the ceremony won
/// (nothing stands, and its late finalizer is refused). Never a pin that survives, or a
/// pairing the revoke fenced.
#[cfg(target_os = "linux")]
#[test]
fn an_overlapping_first_ceremony_and_revoke_in_two_processes_end_consistent_in_either_order() {
    use std::os::unix::fs::MetadataExt as _;

    let (mut revoke_first, mut ceremony_first) = (0_u32, 0_u32);
    for round in 0..8 {
        let fx = Fx::new();
        fx.independent("srv", 3);
        assert!(!fx.journal.exists(), "premise: no journal yet");
        let lock =
            crate::adapters::peer_authority::p2p_config::P2pConfigWriteLock::acquire(&fx.config())
                .expect("the roster lock");
        let inode = std::fs::metadata({
            let mut name = fx.config().into_os_string();
            name.push(".lock");
            PathBuf::from(name)
        })
        .expect("lock file")
        .ino();
        let mut revoke = spawn_scenario(fx.ws(), "revoke");
        let mut ceremony = spawn_scenario(fx.ws(), "race-ceremony");
        // Both are really waiting on this lock (the kernel marks a blocked request `->`).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let table = std::fs::read_to_string("/proc/locks").expect("lock table");
            let waiting = table
                .lines()
                .filter(|line| line.contains("->") && line.contains(&format!(":{inode} ")))
                .count();
            if waiting >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "round {round}: the two processes never both blocked on the lock ({waiting})"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(lock);
        assert!(
            revoke.wait().expect("revoke").success(),
            "round {round}: revoke"
        );
        assert!(
            ceremony.wait().expect("ceremony").success(),
            "round {round}"
        );

        assert!(
            !matches!(authority::roster(fx.ws()),
                P2pConfigState::Present(peers) if peers.iter().any(|p| p.id == "srv")),
            "round {round}: the operator pin survived the revoke"
        );
        match authority::standing(fx.ws(), &peer(3)) {
            Standing::Pairing { .. } => {
                revoke_first += 1;
                assert!(fx.journal.is_paired("srv"), "round {round}");
            }
            Standing::Absent(_) => {
                ceremony_first += 1;
                let late = fx.journal.commit(&id(1));
                assert!(
                    !matches!(late, Ok(GrantState::Committed)),
                    "round {round}: a ceremony the revoke fenced committed afterwards: {late:?}"
                );
                fx.journal.recover().expect("recovery");
                assert!(!authority::any_paired(fx.ws()), "round {round}");
            }
            other => panic!("round {round}: {other:?}"),
        }
    }
    eprintln!("overlap rounds: revoke first {revoke_first}, ceremony first {ceremony_first}");
}

// ── W8: the decision's own I/O, as the kernel sees it ───────────────────────────────

/// The `syscr` counter of the calling thread (read syscalls it has made), from the kernel.
#[cfg(target_os = "linux")]
fn thread_reads() -> u64 {
    std::fs::read_to_string("/proc/thread-self/io")
        .expect("the kernel's per-thread io accounting")
        .lines()
        .find_map(|line| line.strip_prefix("syscr: "))
        .expect("syscr")
        .trim()
        .parse()
        .expect("a count")
}

/// R7-262-06: not helper counters. A decision on a worker thread reads every authority file
/// it joins (the ledger, the roster and the saved routes: at least two read system calls
/// each, counted by the kernel for that very thread), and while it decides it holds an
/// exclusive `flock` on the roster's lock file, which the kernel's own lock table
/// (`/proc/locks`) names as held by this process. A decision that skipped a file, or did not
/// take the lock, fails here. (The barrier is witnessed at its real directory sync by
/// `every_decision_is_one_lock_and_one_fresh_join_with_the_barrier_when_a_ledger_exists`.)
#[cfg(target_os = "linux")]
#[test]
fn a_decision_on_a_worker_thread_really_reads_every_file_and_really_holds_the_roster_lock() {
    use std::os::unix::fs::MetadataExt as _;

    let fx = paired();
    let lock_file = {
        let mut name = fx.config().into_os_string();
        name.push(".lock");
        PathBuf::from(name)
    };
    let inode = std::fs::metadata(&lock_file).expect("the lock file").ino();
    let (parked_tx, parked) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    trace::while_locked(fx.ws(), move || {
        parked_tx.send(()).expect("signal");
        release_rx
            .lock()
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("released");
    });
    let ws = fx.ws().to_path_buf();
    let worker = std::thread::spawn(move || {
        // What the measurement itself costs, on this very thread, with nothing between.
        let first = thread_reads();
        let noise = thread_reads() - first;
        let before = thread_reads();
        let verdict = authority::admission(&ws, &peer(3));
        let reads = thread_reads() - before - noise;
        (verdict, reads)
    });
    parked
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the decision parked while holding the lock");
    let table = std::fs::read_to_string("/proc/locks").expect("the kernel's lock table");
    let held = table.lines().any(|line| {
        line.contains("FLOCK")
            && line.contains("WRITE")
            && line.contains(&format!(" {} ", std::process::id()))
            && line.contains(&format!(":{inode} "))
    });
    release.send(()).expect("release");
    assert!(
        held,
        "the kernel's lock table shows no exclusive flock on {} held by this process:\n{table}",
        lock_file.display()
    );
    let (verdict, reads) = worker.join().expect("join");
    assert_eq!(verdict, PeerDialVerdict::Admit);
    let files = [fx.journal.path.clone(), fx.config(), fx.reach()]
        .iter()
        .filter(|path| path.exists())
        .count();
    assert_eq!(files, 3, "premise: a paired workspace has three files");
    assert!(
        reads >= 2 * files as u64,
        "the decision made {reads} read system calls for {files} files: a file was not read"
    );
}

// ── cost: the numbers the receipt reports ───────────────────────────────────────────

/// Cost of one authorization decision, idle and against a concurrent writer that keeps
/// the roster lock busy (pin and unpin in a loop), on this host, debug build. Printed, not
/// asserted: `cargo test --lib --features relay-server,p2p -- --ignored --nocapture
/// decision_cost`.
#[test]
#[ignore = "micro-benchmark for the receipt"]
fn decision_cost() {
    fn percentiles(
        mut samples: Vec<std::time::Duration>,
    ) -> (std::time::Duration, std::time::Duration) {
        samples.sort();
        (
            samples[samples.len() / 2],
            samples[samples.len() * 95 / 100],
        )
    }
    fn measure(fx: &Fx, n: usize) -> Vec<std::time::Duration> {
        (0..n)
            .map(|_| {
                let started = std::time::Instant::now();
                assert!(fx.admitted(3));
                started.elapsed()
            })
            .collect()
    }
    const N: usize = 2000;
    let never = Fx::new();
    never.independent("mine", 3);
    let (p50, p95) = percentiles(measure(&never, N));
    println!("decision, no ledger, idle:        p50 {p50:?}  p95 {p95:?}  (n={N})");

    let fx = paired();
    let (p50, p95) = percentiles(measure(&fx, N));
    println!("decision, ledger + barrier, idle: p50 {p50:?}  p95 {p95:?}  (n={N})");

    // A writer that holds the roster lock for each roster write (pin, then unpin, each a
    // lock, a temp file, two syncs, a rename and a directory sync): flat out, and paced.
    for (label, pause) in [
        ("flat-out writer", std::time::Duration::ZERO),
        ("writer every 5 ms", std::time::Duration::from_millis(5)),
    ] {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let stop = std::sync::Arc::clone(&stop);
            let config = fx.config();
            std::thread::spawn(move || {
                let key = super::round6_tests::pinned(6);
                let mut writes = 0_usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    authority::pin(&config, "noise", &key).expect("pin");
                    crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
                        &config, "noise",
                    )
                    .expect("unpin");
                    writes += 2;
                    std::thread::sleep(pause);
                }
                writes
            })
        };
        let n = 300;
        let mut denied = 0_usize;
        let samples: Vec<std::time::Duration> = (0..n)
            .map(|_| {
                let started = std::time::Instant::now();
                if !fx.admitted(3) {
                    denied += 1;
                }
                started.elapsed()
            })
            .collect();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let writes = writer.join().expect("writer");
        let max = samples.iter().max().copied().unwrap_or_default();
        let (p50, p95) = percentiles(samples);
        println!(
            "decision, ledger + barrier, {label} ({writes} roster writes): p50 {p50:?}  \
             p95 {p95:?}  max {max:?}  denied (lock busy past 2 s) {denied}  (n={n})"
        );
    }
}
