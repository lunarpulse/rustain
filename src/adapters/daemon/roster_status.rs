//! The host of roster status (Story 26.5, U2): what a server agent's host tells a paired peer
//! about one of its sessions, and what the peer's host keeps of what it was told.
//!
//! One [`StatusHost`] plays both ends. As the **reporter** it answers a subscription with the
//! full current summary, then hands out replacements ([`StatusHost::due`]) for the latest state
//! only: a burst of transitions is one pending report per subscription, never a queue. As the
//! **collector** it asks, renews, and holds the latest report per peer and session.
//!
//! The state it moves is a word and, only when both owners opted in, a price. Authority never
//! rides it: nothing here can open, answer, send or revoke anything on either host.
//!
//! Everything is rechecked on both ends each time it matters: the pairing, the recipient (the
//! ingress, inside the signature), the session instance, both opt-ins and the subscription.
//! The opt-ins are read afresh from the owner's user configuration; off is the default. Time is
//! the monotonic [`Tick`] of the host reading it: a clockless reading fails closed.
//!
//! ```toml
//! [[roster_status.report]]   # this host lets that peer see that session of mine
//! peer = "<paired peer id>"
//! session = "<session name>"
//! cost = false               # prices travel only with this switch on
//!
//! [[roster_status.collect]]  # this host collects that session from that peer
//! peer = "<paired peer id>"
//! session = "<session name>"
//! cost = false               # prices are kept only with this switch on
//! ```

use std::collections::HashMap;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::Deserialize;

use crate::adapters::rap::{
    StatusDoor, StatusEnd, StatusFrame, StatusOp, StatusReason, StatusRefusal, StatusReply,
    StatusScope, StatusSession, StatusSnapshot, StatusState, StatusSummary, StatusUpdate,
};
use crate::adapters::share::clock::{ShareClock, Tick};
use crate::domain::models::PeerId;

/// How often a collector renews each subscription.
pub const RENEW_EVERY: Duration = Duration::from_secs(10);
/// How long a report, or a subscription nobody renewed, is believed.
pub const EXPIRE_AFTER: Duration = Duration::from_secs(30);
/// The most subscriptions a reporter serves, and the most sessions a collector follows.
pub const MAX_SUBSCRIPTIONS: usize = 64;
/// A configuration file larger than this is not read.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// One opt-in: a paired peer and one session, and whether prices may travel for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusGrant {
    pub peer: PeerId,
    pub session: StatusSession,
    pub cost: bool,
}

/// The owner's switches, as read from the user configuration. Empty is off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusPolicy {
    /// Peers this host lets see its sessions.
    pub report: Vec<StatusGrant>,
    /// Sessions this host collects from peers.
    pub collect: Vec<StatusGrant>,
}

impl StatusPolicy {
    #[must_use]
    pub fn is_off(&self) -> bool {
        self.report.is_empty() && self.collect.is_empty()
    }

    fn reports(&self, peer: &PeerId, session: &StatusSession) -> Option<&StatusGrant> {
        self.report
            .iter()
            .find(|grant| grant.peer == *peer && grant.session == *session)
    }

    fn collects(&self, peer: &PeerId, session: &StatusSession) -> Option<&StatusGrant> {
        self.collect
            .iter()
            .find(|grant| grant.peer == *peer && grant.session == *session)
    }
}

#[derive(Deserialize)]
struct RawFile {
    roster_status: Option<RawStatus>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStatus {
    #[serde(default)]
    report: Vec<RawGrant>,
    #[serde(default)]
    collect: Vec<RawGrant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGrant {
    peer: PeerId,
    session: StatusSession,
    #[serde(default)]
    cost: bool,
}

fn grants(raw: Vec<RawGrant>) -> Option<Vec<StatusGrant>> {
    if raw.len() > MAX_SUBSCRIPTIONS {
        return None;
    }
    let grants: Vec<StatusGrant> = raw
        .into_iter()
        .map(|grant| StatusGrant {
            peer: grant.peer,
            session: grant.session,
            cost: grant.cost,
        })
        .collect();
    let repeats = grants.iter().enumerate().any(|(index, grant)| {
        grants[..index]
            .iter()
            .any(|earlier| earlier.peer == grant.peer && earlier.session == grant.session)
    });
    (!repeats).then_some(grants)
}

/// The policy the user configuration at `config` sets. Off for everything else: no file, a file
/// that cannot be read or parsed, one that is not a regular file the owner alone can write, a
/// repeated or unknown entry, or too many. Read afresh each call, so the switches are live.
#[must_use]
pub fn read_status_policy(config: &Path) -> StatusPolicy {
    let Ok(file) = File::open(config) else {
        return StatusPolicy::default();
    };
    let Ok(meta) = file.metadata() else {
        return StatusPolicy::default();
    };
    // Only the owner may have written the switches: a file others can write is no opt-in.
    if !meta.is_file() || meta.permissions().mode() & 0o022 != 0 {
        return StatusPolicy::default();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_CONFIG_BYTES
    {
        return StatusPolicy::default();
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return StatusPolicy::default();
    };
    let Ok(RawFile {
        roster_status: Some(raw),
    }) = toml::from_str::<RawFile>(&text)
    else {
        return StatusPolicy::default();
    };
    match (grants(raw.report), grants(raw.collect)) {
        (Some(report), Some(collect)) => StatusPolicy { report, collect },
        _ => StatusPolicy::default(),
    }
}

/// What the host reads afresh each time: the owner's switches and who is paired now.
pub trait StatusGround: Send + Sync {
    fn policy(&self) -> StatusPolicy;
    fn paired(&self, peer: &PeerId) -> bool;
}

/// What a collector holds of one session of one peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Reported and renewed within [`EXPIRE_AFTER`], on the current subscription.
    Live(StatusSummary),
    /// Not heard from in time, or not confirmed by a fresh subscription: labelled history. It
    /// asks for nothing and carries no price.
    Stale {
        was: StatusState,
        reason: Option<StatusReason>,
    },
}

/// One row of what a collector knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRow {
    pub peer: PeerId,
    pub session: StatusSession,
    pub standing: Standing,
}

/// What applying one received report did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusEffect {
    /// The row now holds this.
    Held(StatusRow),
    /// Nothing changed, and the sender is told this word.
    Refused(StatusRefusal),
}

/// A frame this host owes a peer: renewals, new subscriptions, replacements, ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub to: PeerId,
    pub op: StatusOp,
}

/// The reporter's facts about one of its sessions.
struct Fact {
    incarnation: u64,
    summary: StatusSummary,
}

/// One peer's subscription to one session of this host.
struct Subscription {
    epoch: u64,
    incarnation: u64,
    /// Whether the collector asked for prices.
    cost: bool,
    expires: Tick,
    seq: u64,
    /// What the collector last got, or nothing when it must be sent again.
    sent: Option<StatusSummary>,
}

struct Held {
    incarnation: u64,
    seq: u64,
    summary: StatusSummary,
    seen: Tick,
}

/// One session this host collects.
struct Collected {
    epoch: u64,
    /// When the subscription was last asked for or renewed.
    asked: Option<Tick>,
    /// Whether the reporter confirmed this epoch with a snapshot.
    live: bool,
    held: Option<Held>,
}

struct Inner {
    facts: HashMap<StatusSession, Fact>,
    subs: HashMap<(PeerId, StatusSession), Subscription>,
    collected: HashMap<(PeerId, StatusSession), Collected>,
    next_epoch: u64,
    /// One order for every report and snapshot this host makes, across subscriptions: a
    /// subscription made again never numbers backwards for a collector that still holds an
    /// older one.
    next_seq: u64,
}

pub struct StatusHost {
    ground: Arc<dyn StatusGround>,
    inner: Mutex<Inner>,
}

fn within(since: Tick, span: Duration, now: Tick) -> bool {
    since
        .plus(span)
        .is_some_and(|deadline| now.is_before(deadline))
}

fn project(summary: StatusSummary, priced: bool) -> StatusSummary {
    if priced {
        summary
    } else {
        summary.without_cost()
    }
}

impl StatusHost {
    #[must_use]
    pub fn new(ground: Arc<dyn StatusGround>) -> Self {
        Self {
            ground,
            inner: Mutex::new(Inner {
                facts: HashMap::new(),
                subs: HashMap::new(),
                collected: HashMap::new(),
                next_epoch: rand_core::RngCore::next_u64(&mut rand_core::OsRng),
                next_seq: 0,
            }),
        }
    }

    // ---- the reporter ----------------------------------------------------------------------

    /// Record what session `session` is now, as the instance `incarnation`. Nothing is sent:
    /// [`StatusHost::due`] finds what changed, and a burst of calls is one report.
    pub fn publish(&self, session: StatusSession, incarnation: u64, summary: StatusSummary) {
        if summary.check().is_ok() {
            self.inner.lock().facts.insert(
                session,
                Fact {
                    incarnation,
                    summary,
                },
            );
        }
    }

    /// Whether the owner's configuration lets any peer see prices from this host.
    #[must_use]
    pub fn reports_prices(&self) -> bool {
        self.ground.policy().report.iter().any(|grant| grant.cost)
    }

    /// Answer a subscription: the full current summary, or a refusal. A repeated epoch is a
    /// renewal; another epoch replaces the subscription and starts its order again.
    pub fn subscribe(&self, peer: &PeerId, scope: &StatusScope, now: Tick) -> StatusReply {
        if !self.ground.paired(peer) {
            return StatusReply::Refused(StatusRefusal::NotPermitted);
        }
        let policy = self.ground.policy();
        let Some(grant) = policy.reports(peer, &scope.session) else {
            return StatusReply::Refused(StatusRefusal::NotPermitted);
        };
        let Some(deadline) = now.plus(EXPIRE_AFTER) else {
            return StatusReply::Refused(StatusRefusal::Off);
        };
        let mut inner = self.inner.lock();
        let Some(fact) = inner.facts.get(&scope.session) else {
            return StatusReply::Refused(StatusRefusal::Stale);
        };
        let (incarnation, current) = (fact.incarnation, fact.summary);
        let key = (peer.clone(), scope.session.clone());
        if !inner.subs.contains_key(&key) && inner.subs.len() >= MAX_SUBSCRIPTIONS {
            return StatusReply::Refused(StatusRefusal::Busy);
        }
        let priced = grant.cost && scope.cost;
        let sent = project(current, priced);
        inner.next_seq += 1;
        let seq = inner.next_seq;
        let sub = inner.subs.entry(key).or_insert(Subscription {
            epoch: scope.epoch,
            incarnation,
            cost: scope.cost,
            expires: deadline,
            seq: 0,
            sent: None,
        });
        if sub.epoch != scope.epoch || sub.incarnation != incarnation {
            *sub = Subscription {
                epoch: scope.epoch,
                incarnation,
                cost: scope.cost,
                expires: deadline,
                seq: 0,
                sent: None,
            };
        }
        sub.cost = scope.cost;
        sub.expires = deadline;
        sub.seq = seq;
        sub.sent = Some(sent);
        StatusReply::Snapshot(StatusSnapshot {
            incarnation,
            seq: sub.seq,
            summary: sent,
        })
    }

    /// Everything this host owes its peers now, from fresh state. Each subscription is
    /// rechecked first (pairing, opt-in, expiry, the session instance); one that fails ends,
    /// and the peer is told unless it is no longer paired. A subscription whose projected
    /// summary differs from what the peer last got yields one replacement, the latest.
    /// Collector duties are included: new subscriptions and renewals.
    pub fn due(&self, now: Tick) -> Vec<Outgoing> {
        if !now.is_readable() {
            return Vec::new();
        }
        let policy = self.ground.policy();
        let mut out = Vec::new();
        let mut inner = self.inner.lock();
        self.due_reports(&mut inner, &policy, now, &mut out);
        self.due_asks(&mut inner, &policy, now, &mut out);
        out
    }

    fn due_reports(
        &self,
        inner: &mut Inner,
        policy: &StatusPolicy,
        now: Tick,
        out: &mut Vec<Outgoing>,
    ) {
        let Inner {
            facts,
            subs,
            next_seq,
            ..
        } = inner;
        subs.retain(|(peer, session), sub| {
            let paired = self.ground.paired(peer);
            let grant = policy.reports(peer, session);
            let fact = facts.get(session);
            let valid = paired
                && grant.is_some()
                && fact.is_some_and(|fact| fact.incarnation == sub.incarnation)
                && now.is_before(sub.expires);
            if !valid {
                let expired = !now.is_before(sub.expires);
                if paired && !expired {
                    out.push(Outgoing {
                        to: peer.clone(),
                        op: StatusOp::End(StatusEnd {
                            session: session.clone(),
                            epoch: sub.epoch,
                        }),
                    });
                }
                return false;
            }
            let (Some(grant), Some(fact)) = (grant, fact) else {
                return false;
            };
            let projected = project(fact.summary, grant.cost && sub.cost);
            if sub.sent != Some(projected) {
                *next_seq += 1;
                sub.seq = *next_seq;
                sub.sent = Some(projected);
                out.push(Outgoing {
                    to: peer.clone(),
                    op: StatusOp::Report(StatusUpdate {
                        session: session.clone(),
                        epoch: sub.epoch,
                        incarnation: sub.incarnation,
                        seq: sub.seq,
                        summary: projected,
                    }),
                });
            }
            true
        });
    }

    /// What the peer answered to a report. A refusal ends the subscription, except `stale`:
    /// the report was overtaken (a renewal's snapshot got there first), so the latest state is
    /// sent again, numbered after it.
    pub fn reported(&self, peer: &PeerId, session: &StatusSession, epoch: u64, reply: StatusReply) {
        let StatusReply::Refused(why) = reply else {
            return;
        };
        let mut inner = self.inner.lock();
        let key = (peer.clone(), session.clone());
        let Some(sub) = inner.subs.get_mut(&key).filter(|sub| sub.epoch == epoch) else {
            return;
        };
        if why == StatusRefusal::Stale {
            sub.sent = None;
        } else {
            inner.subs.remove(&key);
        }
    }

    /// A report did not reach the peer: send the latest again with the next [`StatusHost::due`].
    pub fn unsent(&self, peer: &PeerId, session: &StatusSession, epoch: u64) {
        let mut inner = self.inner.lock();
        if let Some(sub) = inner.subs.get_mut(&(peer.clone(), session.clone()))
            && sub.epoch == epoch
        {
            sub.sent = None;
        }
    }

    // ---- the collector ---------------------------------------------------------------------

    fn due_asks(
        &self,
        inner: &mut Inner,
        policy: &StatusPolicy,
        now: Tick,
        out: &mut Vec<Outgoing>,
    ) {
        inner.collected.retain(|(peer, session), _| {
            policy.collects(peer, session).is_some() && self.ground.paired(peer)
        });
        for grant in &policy.collect {
            if !self.ground.paired(&grant.peer) {
                continue;
            }
            let key = (grant.peer.clone(), grant.session.clone());
            let next = inner.next_epoch;
            let entry = inner.collected.entry(key).or_insert(Collected {
                epoch: next,
                asked: None,
                live: false,
                held: None,
            });
            // The price switch is read fresh each tick: switched off, a held price goes now,
            // not with the next snapshot.
            if !grant.cost
                && let Some(held) = entry.held.as_mut()
            {
                held.summary = held.summary.without_cost();
            }
            if entry.live
                && !entry
                    .held
                    .as_ref()
                    .is_some_and(|held| within(held.seen, EXPIRE_AFTER, now))
            {
                // Nothing heard in time: only a fresh subscription restores it.
                entry.live = false;
                entry.asked = None;
            }
            let ask_due = entry
                .asked
                .is_none_or(|asked| !within(asked, RENEW_EVERY, now));
            if !ask_due {
                continue;
            }
            if !entry.live {
                entry.epoch = inner.next_epoch;
                inner.next_epoch = inner.next_epoch.wrapping_add(1);
            }
            entry.asked = Some(now);
            out.push(Outgoing {
                to: grant.peer.clone(),
                op: StatusOp::Subscribe(StatusScope {
                    session: grant.session.clone(),
                    epoch: entry.epoch,
                    cost: grant.cost,
                }),
            });
        }
    }

    /// The answer to a `Subscribe` this host sent `peer`. A snapshot makes the subscription
    /// live; a refusal leaves what was held as history.
    pub fn snapshot(
        &self,
        peer: &PeerId,
        scope: &StatusScope,
        reply: StatusReply,
        now: Tick,
    ) -> StatusEffect {
        let StatusReply::Snapshot(snapshot) = reply else {
            return match reply {
                StatusReply::Refused(why) => StatusEffect::Refused(why),
                _ => StatusEffect::Refused(StatusRefusal::Malformed),
            };
        };
        if !self.ground.paired(peer) || !now.is_readable() {
            return StatusEffect::Refused(StatusRefusal::NotPermitted);
        }
        let policy = self.ground.policy();
        let Some(grant) = policy.collects(peer, &scope.session) else {
            return StatusEffect::Refused(StatusRefusal::NotPermitted);
        };
        let mut inner = self.inner.lock();
        let key = (peer.clone(), scope.session.clone());
        let Some(entry) = inner.collected.get_mut(&key) else {
            return StatusEffect::Refused(StatusRefusal::Stale);
        };
        if entry.epoch != scope.epoch || snapshot.summary.check().is_err() {
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        // A renewal's snapshot must not roll back a report already held for this epoch.
        if entry.live
            && entry.held.as_ref().is_some_and(|held| {
                held.incarnation == snapshot.incarnation && snapshot.seq <= held.seq
            })
        {
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        entry.live = true;
        entry.held = Some(Held {
            incarnation: snapshot.incarnation,
            seq: snapshot.seq,
            summary: project(snapshot.summary, grant.cost),
            seen: now,
        });
        StatusEffect::Held(row(&key, entry, now))
    }

    /// Apply one report received from `from`. It restores nothing: it is taken only on a live
    /// subscription of this epoch and session instance, in order, while both opt-ins stand.
    pub fn apply(&self, from: &PeerId, update: StatusUpdate, now: Tick) -> StatusEffect {
        if !self.ground.paired(from) {
            return StatusEffect::Refused(StatusRefusal::NotPermitted);
        }
        if !now.is_readable() || update.summary.check().is_err() {
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        let policy = self.ground.policy();
        let key = (from.clone(), update.session.clone());
        let mut inner = self.inner.lock();
        let Some(grant) = policy.collects(from, &update.session) else {
            inner.collected.remove(&key);
            return StatusEffect::Refused(StatusRefusal::NotPermitted);
        };
        let Some(entry) = inner.collected.get_mut(&key) else {
            return StatusEffect::Refused(StatusRefusal::Stale);
        };
        let fresh = entry
            .held
            .as_ref()
            .is_some_and(|held| within(held.seen, EXPIRE_AFTER, now));
        if !entry.live || entry.epoch != update.epoch || !fresh {
            entry.live = false;
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        let Some(held) = entry.held.as_mut() else {
            return StatusEffect::Refused(StatusRefusal::Stale);
        };
        if held.incarnation != update.incarnation {
            // Another instance of the session: this subscription is over, a new one is needed.
            entry.live = false;
            entry.asked = None;
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        if update.seq <= held.seq {
            return StatusEffect::Refused(StatusRefusal::Stale);
        }
        held.seq = update.seq;
        held.summary = project(update.summary, grant.cost);
        held.seen = now;
        StatusEffect::Held(row(&key, entry, now))
    }

    /// Either side ended the subscription of `epoch`. A collector keeps what it held as
    /// history and asks again later.
    pub fn end(&self, from: &PeerId, end: &StatusEnd, now: Tick) {
        let key = (from.clone(), end.session.clone());
        let mut inner = self.inner.lock();
        if inner
            .subs
            .get(&key)
            .is_some_and(|sub| sub.epoch == end.epoch)
        {
            inner.subs.remove(&key);
        }
        if let Some(entry) = inner.collected.get_mut(&key)
            && entry.epoch == end.epoch
        {
            entry.live = false;
            entry.asked = Some(now);
        }
    }

    /// The pairing with `peer` is gone: everything held of it or owed to it is discarded.
    pub fn revoke_peer(&self, peer: &PeerId) {
        let mut inner = self.inner.lock();
        inner.subs.retain(|(owner, _), _| owner != peer);
        inner.collected.retain(|(owner, _), _| owner != peer);
    }

    /// What this host knows of each session it collects, in a fixed order. A row whose last
    /// report is older than [`EXPIRE_AFTER`], or that no fresh subscription confirmed, is
    /// history.
    #[must_use]
    pub fn rows(&self, now: Tick) -> Vec<StatusRow> {
        let inner = self.inner.lock();
        let mut rows: Vec<StatusRow> = inner
            .collected
            .iter()
            .filter(|(_, entry)| entry.held.is_some())
            .map(|(key, entry)| row(key, entry, now))
            .collect();
        rows.sort_by(|a, b| {
            (a.peer.as_str(), a.session.as_str()).cmp(&(b.peer.as_str(), b.session.as_str()))
        });
        rows
    }
}

fn row(key: &(PeerId, StatusSession), entry: &Collected, now: Tick) -> StatusRow {
    let held = entry.held.as_ref();
    let standing = match held {
        Some(held) if entry.live && within(held.seen, EXPIRE_AFTER, now) => {
            Standing::Live(held.summary)
        }
        Some(held) => Standing::Stale {
            was: held.summary.state,
            reason: held.summary.reason,
        },
        // Callers pass only entries that hold something.
        None => Standing::Stale {
            was: StatusState::Working,
            reason: None,
        },
    };
    StatusRow {
        peer: key.0.clone(),
        session: key.1.clone(),
        standing,
    }
}

/// The user configuration and the paired set, read afresh.
pub struct ConfigGround<P> {
    config: PathBuf,
    paired: P,
}

impl<P: Fn(&PeerId) -> bool + Send + Sync> ConfigGround<P> {
    #[must_use]
    pub fn new(config: PathBuf, paired: P) -> Self {
        Self { config, paired }
    }
}

impl<P: Fn(&PeerId) -> bool + Send + Sync> StatusGround for ConfigGround<P> {
    fn policy(&self) -> StatusPolicy {
        read_status_policy(&self.config)
    }

    fn paired(&self, peer: &PeerId) -> bool {
        (self.paired)(peer)
    }
}

/// What the ingress hands a read status frame to: the host behind the door, off the runtime's
/// threads (it reads the configuration and the pairing from disk).
pub struct StatusService {
    host: Arc<StatusHost>,
    clock: Arc<dyn ShareClock>,
}

impl StatusService {
    #[must_use]
    pub fn new(host: Arc<StatusHost>, clock: Arc<dyn ShareClock>) -> Self {
        Self { host, clock }
    }
}

#[async_trait]
impl StatusDoor for StatusService {
    async fn enabled(&self) -> bool {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || !host.ground.policy().is_off())
            .await
            .unwrap_or(false)
    }

    async fn handle(&self, from: &PeerId, frame: StatusFrame) -> StatusReply {
        let host = Arc::clone(&self.host);
        let from = from.clone();
        let now = self.clock.now();
        tokio::task::spawn_blocking(move || {
            // A peer with no grant of its own is told `off`, as when nothing is granted: it
            // learns nothing of what is set for others.
            let policy = host.ground.policy();
            if !policy
                .report
                .iter()
                .chain(&policy.collect)
                .any(|grant| grant.peer == from)
            {
                return StatusReply::Refused(StatusRefusal::Off);
            }
            match frame.op {
                StatusOp::Subscribe(scope) => host.subscribe(&from, &scope, now),
                StatusOp::Report(update) => match host.apply(&from, update, now) {
                    StatusEffect::Held(_) => StatusReply::Accepted,
                    StatusEffect::Refused(why) => StatusReply::Refused(why),
                },
                StatusOp::End(end) => {
                    host.end(&from, &end, now);
                    StatusReply::Accepted
                }
            }
        })
        .await
        .unwrap_or(StatusReply::Refused(StatusRefusal::Off))
    }
}

#[cfg(test)]
#[path = "roster_status_tests.rs"]
mod tests;
