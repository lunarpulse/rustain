//! Two hosts over the real [`StatusHost`]: a reporter and a collector, joined by a pump that
//! carries each frame the way the wiring units will (answers included). Time is a [`Tick`] the
//! test moves; the switches and the pairing are whatever the test says they are now.

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt as _;

use super::*;

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&[seed; 32]).unwrap()
}

fn session(name: &str) -> StatusSession {
    StatusSession::parse(name).unwrap()
}

fn at(seconds: u64) -> Tick {
    Tick::at([9; 16], seconds * 1_000_000_000)
}

fn summary(state: StatusState, reason: Option<StatusReason>) -> StatusSummary {
    StatusSummary {
        state,
        reason,
        spend: None,
        allowance: None,
    }
}

fn priced(spend: Option<u64>, allowance: Option<u64>) -> StatusSummary {
    StatusSummary {
        spend,
        allowance,
        ..summary(StatusState::Working, None)
    }
}

struct Ground {
    policy: Mutex<StatusPolicy>,
    paired: Mutex<HashSet<PeerId>>,
}

impl Ground {
    fn new(policy: StatusPolicy, paired: &[PeerId]) -> Arc<Self> {
        Arc::new(Self {
            policy: Mutex::new(policy),
            paired: Mutex::new(paired.iter().cloned().collect()),
        })
    }
}

impl StatusGround for Ground {
    fn policy(&self) -> StatusPolicy {
        self.policy.lock().clone()
    }

    fn paired(&self, peer: &PeerId) -> bool {
        self.paired.lock().contains(peer)
    }
}

fn grant(peer: &PeerId, session: &StatusSession, cost: bool) -> StatusGrant {
    StatusGrant {
        peer: peer.clone(),
        session: session.clone(),
        cost,
    }
}

/// The reporter `r` shows session `s` to the collector `c`; both opted in, prices on or off.
struct Rig {
    r: PeerId,
    c: PeerId,
    s: StatusSession,
    reporter: StatusHost,
    reporter_ground: Arc<Ground>,
    collector: StatusHost,
    collector_ground: Arc<Ground>,
}

fn rig(reporter_cost: bool, collector_cost: bool) -> Rig {
    let (r, c, s) = (peer(1), peer(2), session("srv-1"));
    let reporter_ground = Ground::new(
        StatusPolicy {
            report: vec![grant(&c, &s, reporter_cost)],
            collect: Vec::new(),
        },
        std::slice::from_ref(&c),
    );
    let collector_ground = Ground::new(
        StatusPolicy {
            report: Vec::new(),
            collect: vec![grant(&r, &s, collector_cost)],
        },
        std::slice::from_ref(&r),
    );
    Rig {
        reporter: StatusHost::new(reporter_ground.clone()),
        collector: StatusHost::new(collector_ground.clone()),
        reporter_ground,
        collector_ground,
        r,
        c,
        s,
    }
}

impl Rig {
    /// Carry every frame either host owes now, once, in both directions.
    fn pump(&mut self, now: Tick) {
        for owed in self.collector.due(now) {
            let StatusOp::Subscribe(scope) = owed.op else {
                continue;
            };
            let reply = self.reporter.subscribe(&self.c, &scope, now);
            self.collector.snapshot(&self.r, &scope, reply, now);
        }
        for owed in self.reporter.due(now) {
            self.deliver(owed.op, now);
        }
    }

    /// Hand one frame of the reporter to the collector and the answer back.
    fn deliver(&mut self, op: StatusOp, now: Tick) -> StatusReply {
        match op {
            StatusOp::Report(update) => {
                let (session, epoch) = (update.session.clone(), update.epoch);
                let effect = self.collector.apply(&self.r, update, now);
                let reply = match &effect {
                    StatusEffect::Held(_) => StatusReply::Accepted,
                    StatusEffect::Refused(why) => StatusReply::Refused(*why),
                };
                self.reporter.reported(&self.c, &session, epoch, reply);
                reply
            }
            StatusOp::End(end) => {
                self.collector.end(&self.r, &end, now);
                StatusReply::Accepted
            }
            StatusOp::Subscribe(_) => unreachable!("the reporter never subscribes here"),
        }
    }

    fn only_row(&self, now: Tick) -> StatusRow {
        let mut rows = self.collector.rows(now);
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows.remove(0)
    }

    fn live(&self, now: Tick) -> StatusSummary {
        match self.only_row(now).standing {
            Standing::Live(summary) => summary,
            other => panic!("expected a live row, got {other:?}"),
        }
    }

    /// A report the reporter owes now, taken but not yet delivered.
    fn queued_report(&self, now: Tick) -> StatusUpdate {
        let mut owed = self.reporter.due(now);
        assert_eq!(owed.len(), 1, "{owed:?}");
        match owed.remove(0).op {
            StatusOp::Report(update) => update,
            other => panic!("expected a report, got {other:?}"),
        }
    }
}

#[test]
fn a_session_is_followed_from_working_through_a_permission_wait_to_finished() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    assert_eq!(
        rig.live(at(1)),
        summary(StatusState::Working, None),
        "a reason is absent while there is none"
    );

    let waiting = summary(StatusState::Blocked, Some(StatusReason::Permission));
    rig.reporter.publish(s.clone(), 1, waiting);
    rig.pump(at(2));
    assert_eq!(rig.live(at(2)), waiting);

    let done = summary(StatusState::Finished, None);
    rig.reporter.publish(s, 1, done);
    rig.pump(at(3));
    assert_eq!(rig.live(at(3)), done);
}

#[test]
fn a_burst_of_transitions_is_one_report_of_the_latest_and_never_a_queue() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    for _ in 0..50 {
        rig.reporter.publish(
            s.clone(),
            1,
            summary(StatusState::Blocked, Some(StatusReason::Question)),
        );
        rig.reporter
            .publish(s.clone(), 1, summary(StatusState::Working, None));
    }
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Finished, None));
    let update = rig.queued_report(at(2));
    assert_eq!(update.summary, summary(StatusState::Finished, None));
    assert!(
        rig.reporter.due(at(2)).is_empty(),
        "what was taken is not owed twice"
    );

    // A report that did not reach the peer is the latest again, not a lost transition.
    rig.reporter.unsent(&rig.c, &s, update.epoch);
    let again = rig.queued_report(at(2));
    assert_eq!(again.summary, update.summary);
    assert!(again.seq > update.seq);
}

#[test]
fn prices_are_zero_when_zero_absent_when_absent_and_withdrawn_with_the_cost_switch_alone() {
    let mut rig = rig(true, true);
    let s = rig.s.clone();
    let blocked = |spend, allowance| StatusSummary {
        spend,
        allowance,
        ..summary(StatusState::Blocked, Some(StatusReason::Permission))
    };

    rig.reporter.publish(s.clone(), 1, blocked(None, None));
    rig.pump(at(1));
    assert_eq!(
        rig.live(at(1)),
        blocked(None, None),
        "no price is not $0.00"
    );

    rig.reporter.publish(s.clone(), 1, blocked(Some(0), None));
    rig.pump(at(2));
    assert_eq!(rig.live(at(2)).spend, Some(0), "$0.00 is a value");

    rig.reporter
        .publish(s.clone(), 1, blocked(Some(420_000), Some(2_000_000)));
    rig.pump(at(3));
    assert_eq!(rig.live(at(3)), blocked(Some(420_000), Some(2_000_000)));

    // The reporter withdraws cost only: both fields go, the row and its state stay.
    rig.reporter_ground.policy.lock().report[0].cost = false;
    rig.pump(at(4));
    assert_eq!(rig.live(at(4)), blocked(None, None));
    assert_eq!(rig.collector.rows(at(4)).len(), 1);
}

#[test]
fn a_collector_with_cost_off_keeps_no_price_even_from_a_report_already_on_its_way() {
    let mut rig = rig(true, true);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    rig.reporter.publish(s, 1, priced(Some(5), Some(9)));
    let on_its_way = rig.queued_report(at(2));
    assert_eq!(
        on_its_way.summary.spend,
        Some(5),
        "control: it was sent priced"
    );

    rig.collector_ground.policy.lock().collect[0].cost = false;
    rig.deliver(StatusOp::Report(on_its_way), at(2));
    let held = rig.live(at(2));
    assert_eq!((held.spend, held.allowance), (None, None));
    assert_eq!(held.state, StatusState::Working, "the row stays");
}

#[test]
fn the_reporters_own_cost_switch_decides_even_when_the_collector_asks_for_prices() {
    let mut rig = rig(false, true);
    let s = rig.s.clone();
    rig.reporter.publish(s, 1, priced(Some(5), Some(9)));
    rig.pump(at(1));
    let held = rig.live(at(1));
    assert_eq!((held.spend, held.allowance), (None, None));
}

#[test]
fn an_update_queued_before_an_opt_out_cannot_bring_the_row_back() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    rig.reporter.publish(
        s.clone(),
        1,
        summary(StatusState::Blocked, Some(StatusReason::Peer)),
    );
    let queued = rig.queued_report(at(2));

    // The collector's owner opts out while the update is on its way.
    rig.collector_ground.policy.lock().collect.clear();
    let effect = rig.collector.apply(&rig.r, queued, at(2));
    assert_eq!(effect, StatusEffect::Refused(StatusRefusal::NotPermitted));
    assert!(
        rig.collector.rows(at(2)).is_empty(),
        "the row is gone, not stale"
    );

    // Opting back in starts from nothing: only a fresh subscription's snapshot fills it.
    rig.collector_ground
        .policy
        .lock()
        .collect
        .push(grant(&rig.r, &s, false));
    assert!(rig.collector.rows(at(3)).is_empty());
}

#[test]
fn the_reporters_opt_out_ends_the_subscription_and_a_report_taken_earlier_cannot_restore_it() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    rig.reporter.publish(
        s.clone(),
        1,
        summary(StatusState::Blocked, Some(StatusReason::Permission)),
    );
    let queued = rig.queued_report(at(2));

    rig.reporter_ground.policy.lock().report.clear();
    rig.reporter
        .publish(s, 1, summary(StatusState::Finished, None));
    let owed = rig.reporter.due(at(3));
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert!(
        matches!(owed[0].op, StatusOp::End(_)),
        "after an opt-out the reporter sends no state, only the end: {owed:?}"
    );
    rig.deliver(owed[0].op.clone(), at(3));

    let effect = rig.collector.apply(&rig.r, queued, at(3));
    assert_eq!(effect, StatusEffect::Refused(StatusRefusal::Stale));
    assert!(
        matches!(rig.only_row(at(3)).standing, Standing::Stale { .. }),
        "history, never live again"
    );
    // Even a fresh subscribe is refused while the owner has not opted in.
    rig.pump(at(20));
    assert!(matches!(
        rig.only_row(at(20)).standing,
        Standing::Stale { .. }
    ));
}

#[test]
fn a_replaced_session_ends_the_old_subscription_and_an_old_instance_cannot_restore_it() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    let waiting = summary(StatusState::Blocked, Some(StatusReason::Permission));
    rig.reporter.publish(s.clone(), 1, waiting);
    rig.pump(at(1));
    assert_eq!(rig.live(at(1)), waiting);

    // The server restarts the session: a new instance. The reporter ends the subscription
    // and sends none of the new instance's state down it.
    rig.reporter
        .publish(s.clone(), 2, summary(StatusState::Working, None));
    let owed = rig.reporter.due(at(2));
    assert!(
        matches!(
            owed[..],
            [Outgoing {
                op: StatusOp::End(_),
                ..
            }]
        ),
        "{owed:?}"
    );

    // A report of another instance on a live subscription is refused too, and ends it.
    let mut rig = rig_with_live(waiting);
    let forged = StatusUpdate {
        session: rig.s.clone(),
        epoch: current_epoch(&rig),
        incarnation: 2,
        seq: 99,
        summary: summary(StatusState::Finished, None),
    };
    assert_eq!(
        rig.collector.apply(&rig.r, forged, at(2)),
        StatusEffect::Refused(StatusRefusal::Stale)
    );
    assert!(matches!(
        rig.only_row(at(2)).standing,
        Standing::Stale { .. }
    ));

    // Only a fresh subscription restores the row, with the new instance's own snapshot.
    rig.reporter
        .publish(rig.s.clone(), 2, summary(StatusState::Working, None));
    rig.pump(at(2));
    assert_eq!(rig.live(at(2)), summary(StatusState::Working, None));
}

fn rig_with_live(held: StatusSummary) -> Rig {
    let mut rig = rig(false, false);
    rig.reporter.publish(rig.s.clone(), 1, held);
    rig.pump(at(1));
    rig
}

fn current_epoch(rig: &Rig) -> u64 {
    rig.collector
        .inner
        .lock()
        .collected
        .values()
        .next()
        .unwrap()
        .epoch
}

#[test]
fn silence_turns_a_blocked_row_into_neutral_history_and_only_a_fresh_snapshot_restores_it() {
    let rig = rig_with_live(summary(
        StatusState::Blocked,
        Some(StatusReason::Permission),
    ));
    assert!(matches!(rig.only_row(at(20)).standing, Standing::Live(_)));
    let old_epoch = current_epoch(&rig);

    // The peer goes quiet: past the expiry the row is history, with no price and no ask.
    assert_eq!(
        rig.only_row(at(31)).standing,
        Standing::Stale {
            was: StatusState::Blocked,
            reason: Some(StatusReason::Permission)
        }
    );

    // A late report of the old subscription cannot make it live.
    let late = StatusUpdate {
        session: rig.s.clone(),
        epoch: old_epoch,
        incarnation: 1,
        seq: 50,
        summary: summary(StatusState::Working, None),
    };
    assert_eq!(
        rig.collector.apply(&rig.r, late, at(31)),
        StatusEffect::Refused(StatusRefusal::Stale)
    );
    assert!(matches!(
        rig.only_row(at(31)).standing,
        Standing::Stale { .. }
    ));

    // Reconnecting asks again under a new epoch; the snapshot is what makes it live.
    let owed = rig.collector.due(at(31));
    let [
        Outgoing {
            op: StatusOp::Subscribe(scope),
            ..
        },
    ] = &owed[..]
    else {
        panic!("one fresh subscription: {owed:?}");
    };
    assert_ne!(scope.epoch, old_epoch);
    assert!(matches!(
        rig.only_row(at(31)).standing,
        Standing::Stale { .. }
    ));
    let reply = rig.reporter.subscribe(&rig.c, scope, at(31));
    rig.collector.snapshot(&rig.r, scope, reply, at(31));
    assert!(matches!(rig.only_row(at(31)).standing, Standing::Live(_)));
}

#[test]
fn renewals_keep_a_quiet_session_live_and_an_unrenewed_subscription_expires() {
    let mut rig = rig_with_live(summary(StatusState::Working, None));
    for second in [10, 20, 30, 40, 50] {
        rig.pump(at(second));
        assert!(
            matches!(rig.only_row(at(second)).standing, Standing::Live(_)),
            "renewed at {second}"
        );
    }
    assert!(matches!(rig.only_row(at(55)).standing, Standing::Live(_)));

    // Nobody renews for longer than the expiry: the reporter drops the subscription and sends
    // nothing more down it, even for a change.
    rig.reporter
        .publish(rig.s.clone(), 1, summary(StatusState::Finished, None));
    assert!(rig.reporter.due(at(90)).is_empty());
    assert!(rig.reporter.inner.lock().subs.is_empty());
}

#[test]
fn without_an_opt_in_a_pairing_or_a_clock_nothing_is_reported_or_taken() {
    let rig = rig(true, true);
    let scope = StatusScope {
        session: rig.s.clone(),
        epoch: 1,
        cost: true,
    };
    rig.reporter
        .publish(rig.s.clone(), 1, summary(StatusState::Working, None));
    assert!(
        matches!(
            rig.reporter.subscribe(&rig.c, &scope, at(1)),
            StatusReply::Snapshot(_)
        ),
        "control"
    );

    let stranger = peer(9);
    assert_eq!(
        rig.reporter.subscribe(&stranger, &scope, at(1)),
        StatusReply::Refused(StatusRefusal::NotPermitted),
        "not opted in, not paired"
    );
    rig.reporter_ground.paired.lock().insert(stranger.clone());
    assert_eq!(
        rig.reporter.subscribe(&stranger, &scope, at(1)),
        StatusReply::Refused(StatusRefusal::NotPermitted),
        "paired is not an opt-in"
    );
    let other = StatusScope {
        session: session("another"),
        ..scope.clone()
    };
    assert_eq!(
        rig.reporter.subscribe(&rig.c, &other, at(1)),
        StatusReply::Refused(StatusRefusal::NotPermitted),
        "an opt-in is for one session"
    );
    rig.reporter_ground.paired.lock().remove(&rig.c);
    assert_eq!(
        rig.reporter.subscribe(&rig.c, &scope, at(1)),
        StatusReply::Refused(StatusRefusal::NotPermitted),
        "the pairing is rechecked"
    );
    rig.reporter_ground.paired.lock().insert(rig.c.clone());
    assert_eq!(
        rig.reporter.subscribe(&rig.c, &scope, Tick::clockless()),
        StatusReply::Refused(StatusRefusal::Off),
        "no clock, no subscription"
    );
    assert!(rig.reporter.due(Tick::clockless()).is_empty());

    let update = StatusUpdate {
        session: rig.s.clone(),
        epoch: 1,
        incarnation: 1,
        seq: 1,
        summary: summary(StatusState::Working, None),
    };
    assert_eq!(
        rig.collector.apply(&stranger, update.clone(), at(1)),
        StatusEffect::Refused(StatusRefusal::NotPermitted)
    );
    assert_eq!(
        rig.collector.apply(&rig.r, update, at(1)),
        StatusEffect::Refused(StatusRefusal::Stale),
        "paired and opted in, but never subscribed"
    );
}

#[test]
fn revoking_the_pairing_discards_everything_held_of_or_owed_to_the_peer() {
    let rig = rig_with_live(summary(StatusState::Blocked, Some(StatusReason::Peer)));
    rig.collector_ground.paired.lock().clear();
    rig.collector.revoke_peer(&rig.r);
    assert!(
        rig.collector.rows(at(2)).is_empty(),
        "no history of a revoked peer"
    );

    rig.reporter_ground.paired.lock().clear();
    rig.reporter.revoke_peer(&rig.c);
    assert!(rig.reporter.inner.lock().subs.is_empty());
    rig.reporter
        .publish(rig.s.clone(), 1, summary(StatusState::Finished, None));
    assert!(rig.reporter.due(at(3)).is_empty());
    assert!(
        rig.collector.due(at(3)).is_empty(),
        "nothing is asked of an unpaired peer"
    );
}

#[test]
fn a_reporter_serves_at_most_sixty_four_subscriptions() {
    let sessions: Vec<StatusSession> = (0..=MAX_SUBSCRIPTIONS)
        .map(|n| session(&format!("s{n}")))
        .collect();
    let collector = peer(2);
    let ground = Ground::new(
        StatusPolicy {
            report: sessions
                .iter()
                .map(|s| grant(&collector, s, false))
                .collect(),
            collect: Vec::new(),
        },
        std::slice::from_ref(&collector),
    );
    let host = StatusHost::new(ground);
    for (n, s) in sessions.iter().enumerate() {
        host.publish(s.clone(), 1, summary(StatusState::Working, None));
        let scope = StatusScope {
            session: s.clone(),
            epoch: 1,
            cost: false,
        };
        let reply = host.subscribe(&collector, &scope, at(1));
        if n < MAX_SUBSCRIPTIONS {
            assert!(matches!(reply, StatusReply::Snapshot(_)), "{n}");
        } else {
            assert_eq!(reply, StatusReply::Refused(StatusRefusal::Busy));
        }
    }
    // A renewal of one already served is not a new one.
    let renew = StatusScope {
        session: sessions[0].clone(),
        epoch: 1,
        cost: false,
    };
    assert!(matches!(
        host.subscribe(&collector, &renew, at(2)),
        StatusReply::Snapshot(_)
    ));
}

#[test]
fn a_report_older_than_the_one_held_is_dropped() {
    let mut rig = rig_with_live(summary(StatusState::Working, None));
    rig.reporter.publish(
        rig.s.clone(),
        1,
        summary(StatusState::Blocked, Some(StatusReason::Permission)),
    );
    let newer = rig.queued_report(at(2));
    let mut older = newer.clone();
    older.seq -= 1;
    older.summary = summary(StatusState::Finished, None);
    rig.deliver(StatusOp::Report(newer.clone()), at(2));
    assert_eq!(
        rig.collector.apply(&rig.r, older, at(3)),
        StatusEffect::Refused(StatusRefusal::Stale)
    );
    assert_eq!(rig.live(at(3)).state, StatusState::Blocked);
    assert_eq!(
        rig.collector.apply(&rig.r, newer, at(3)),
        StatusEffect::Refused(StatusRefusal::Stale),
        "a replay of the same report is not newer"
    );
}

fn write_config(dir: &Path, text: &str, mode: u32) -> PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

fn config_text(peer: &PeerId) -> String {
    format!(
        "[ui]\ntheme = \"x\"\n\n[[roster_status.report]]\npeer = \"{p}\"\nsession = \"srv-1\"\n\n\
         [[roster_status.collect]]\npeer = \"{p}\"\nsession = \"srv-2\"\ncost = true\n",
        p = peer.as_str()
    )
}

#[test]
fn the_owners_configuration_is_the_only_switch_and_everything_else_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let p = peer(3);

    assert!(
        read_status_policy(&dir.path().join("absent.toml")).is_off(),
        "no file"
    );
    let path = write_config(dir.path(), &config_text(&p), 0o600);
    let policy = read_status_policy(&path);
    assert_eq!(
        policy,
        StatusPolicy {
            report: vec![grant(&p, &session("srv-1"), false)],
            collect: vec![grant(&p, &session("srv-2"), true)],
        },
        "cost is off unless it is said, per entry and per side"
    );

    // The same text in a file someone else could have written is no opt-in.
    for mode in [0o620, 0o602, 0o666] {
        let path = write_config(dir.path(), &config_text(&p), mode);
        assert!(read_status_policy(&path).is_off(), "{mode:o}");
    }

    let bad = [
        ("no table", "[ui]\ntheme = \"x\"\n".to_owned()),
        ("not toml", "[[roster_status".to_owned()),
        (
            "an unknown key",
            format!(
                "[[roster_status.report]]\npeer = \"{}\"\nsession = \"a\"\nadmin = true\n",
                p.as_str()
            ),
        ),
        (
            "an unknown peer id",
            "[[roster_status.report]]\npeer = \"nobody\"\nsession = \"a\"\n".to_owned(),
        ),
        (
            "a bad session name",
            format!(
                "[[roster_status.report]]\npeer = \"{}\"\nsession = \"a b\"\n",
                p.as_str()
            ),
        ),
        (
            "a session twice for one peer",
            format!(
                "[[roster_status.report]]\npeer = \"{p}\"\nsession = \"a\"\n\
                 [[roster_status.report]]\npeer = \"{p}\"\nsession = \"a\"\ncost = true\n",
                p = p.as_str()
            ),
        ),
        (
            "a cost that is not a switch",
            format!(
                "[[roster_status.report]]\npeer = \"{}\"\nsession = \"a\"\ncost = \"yes\"\n",
                p.as_str()
            ),
        ),
    ];
    for (what, text) in bad {
        let path = write_config(dir.path(), &text, 0o600);
        assert!(read_status_policy(&path).is_off(), "{what}");
    }
    let many: String = (0..=MAX_SUBSCRIPTIONS)
        .map(|n| {
            format!(
                "[[roster_status.report]]\npeer = \"{}\"\nsession = \"s{n}\"\n",
                p.as_str()
            )
        })
        .collect();
    assert!(
        read_status_policy(&write_config(dir.path(), &many, 0o600)).is_off(),
        "too many"
    );

    let link = dir.path().join("link.toml");
    let real = write_config(dir.path(), &config_text(&p), 0o600);
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(
        !read_status_policy(&link).is_off(),
        "a link to the owner's file is the file"
    );
    let directory = dir.path().join("dir.toml");
    std::fs::create_dir(&directory).unwrap();
    assert!(
        read_status_policy(&directory).is_off(),
        "not a regular file"
    );
}

struct FixedClock(Tick);

impl ShareClock for FixedClock {
    fn now(&self) -> Tick {
        self.0
    }
}

#[tokio::test]
async fn the_door_serves_a_paired_opted_in_peer_and_is_off_for_everyone_else() {
    let rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    let c = rig.c.clone();
    let reporter_ground = rig.reporter_ground.clone();
    let door = StatusService::new(Arc::new(rig.reporter), Arc::new(FixedClock(at(1))));
    assert!(door.enabled().await);

    let subscribe = |epoch| StatusFrame {
        to: peer(1),
        op: StatusOp::Subscribe(StatusScope {
            session: s.clone(),
            epoch,
            cost: false,
        }),
    };
    let reply = door.handle(&c, subscribe(4)).await;
    assert!(
        matches!(reply, StatusReply::Snapshot(snapshot) if snapshot.seq == 1),
        "{reply:?}"
    );
    assert_eq!(
        door.handle(&peer(9), subscribe(5)).await,
        StatusReply::Refused(StatusRefusal::Off),
        "a peer with no grant of its own is told `off`, not that others are permitted"
    );
    let end = StatusFrame {
        to: peer(1),
        op: StatusOp::End(StatusEnd {
            session: s.clone(),
            epoch: 4,
        }),
    };
    assert_eq!(door.handle(&c, end).await, StatusReply::Accepted);

    reporter_ground.policy.lock().report.clear();
    assert!(
        !door.enabled().await,
        "off when the owner has opted nothing in"
    );
}

fn scope(rig: &Rig, epoch: u64) -> StatusScope {
    StatusScope {
        session: rig.s.clone(),
        epoch,
        cost: false,
    }
}

fn snapshot_seq(reply: StatusReply) -> u64 {
    match reply {
        StatusReply::Snapshot(snapshot) => snapshot.seq,
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

#[test]
fn a_subscription_made_again_never_numbers_backwards() {
    let rig = rig(false, false);
    rig.reporter
        .publish(rig.s.clone(), 1, summary(StatusState::Working, None));
    let first = snapshot_seq(rig.reporter.subscribe(&rig.c, &scope(&rig, 1), at(1)));
    let renewal = snapshot_seq(rig.reporter.subscribe(&rig.c, &scope(&rig, 1), at(2)));
    let remade = snapshot_seq(rig.reporter.subscribe(&rig.c, &scope(&rig, 2), at(3)));
    assert!(
        first < renewal && renewal < remade,
        "{first} {renewal} {remade}"
    );
}

#[test]
fn a_report_overtaken_by_a_renewals_snapshot_is_sent_again_and_the_row_catches_up() {
    let mut rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    rig.pump(at(1));
    // The session blocks; the report is made but delayed behind other frames.
    let waiting = summary(StatusState::Blocked, Some(StatusReason::Permission));
    rig.reporter.publish(s.clone(), 1, waiting);
    let delayed = rig.queued_report(at(2));
    // Meanwhile the collector's renewal is answered, and holds the newer snapshot.
    rig.pump(at(12));
    assert_eq!(rig.live(at(12)), waiting);
    // The delayed report arrives: refused as old, and the reporter keeps the subscription.
    let reply = rig.deliver(StatusOp::Report(delayed), at(12));
    assert_eq!(reply, StatusReply::Refused(StatusRefusal::Stale));
    // The next state change reaches the collector: the row is not frozen on the snapshot.
    let done = summary(StatusState::Finished, None);
    rig.reporter.publish(s, 1, done);
    rig.pump(at(13));
    assert_eq!(rig.live(at(13)), done);
}

#[test]
fn a_price_the_collector_no_longer_allows_goes_with_the_next_tick_not_the_next_snapshot() {
    let mut rig = rig(true, true);
    let s = rig.s.clone();
    rig.reporter
        .publish(s, 1, priced(Some(420_000), Some(2_000_000)));
    rig.pump(at(1));
    assert_eq!(rig.live(at(1)).spend, Some(420_000), "priced while allowed");
    rig.collector_ground.policy.lock().collect[0].cost = false;
    let _ = rig.collector.due(at(2));
    let held = rig.live(at(2));
    assert_eq!(
        (held.spend, held.allowance),
        (None, None),
        "withdrawn at once; the agent stays"
    );
    assert_eq!(held.state, StatusState::Working);
}

#[tokio::test]
async fn a_peer_with_no_grant_of_its_own_cannot_tell_whether_status_is_on_for_others() {
    let rig = rig(false, false);
    let s = rig.s.clone();
    rig.reporter
        .publish(s.clone(), 1, summary(StatusState::Working, None));
    let door = StatusService::new(Arc::new(rig.reporter), Arc::new(FixedClock(at(1))));
    let frame = |to: u8| StatusFrame {
        to: peer(to),
        op: StatusOp::Subscribe(StatusScope {
            session: s.clone(),
            epoch: 1,
            cost: false,
        }),
    };
    // Nobody is granted this session but `c`: another peer is told what it would be told if
    // nothing at all were set.
    assert_eq!(
        door.handle(&peer(9), frame(1)).await,
        StatusReply::Refused(StatusRefusal::Off)
    );
    // A granted peer asking for a session it has no grant for is a different answer.
    let other = StatusFrame {
        to: peer(1),
        op: StatusOp::Subscribe(StatusScope {
            session: session("elsewhere"),
            epoch: 1,
            cost: false,
        }),
    };
    assert_eq!(
        door.handle(&rig.c, other).await,
        StatusReply::Refused(StatusRefusal::NotPermitted)
    );
}
