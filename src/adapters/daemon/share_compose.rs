//! The daemon's composition of guest links over the peer transport (Story 26.4).
//!
//! Default off. Nothing here exists unless the daemon composed paired conversation (the
//! issuer lives inside the conversation session: its session, its pairing authority) and a
//! peer transport; then one [`ShareHost`] is built. It is both ends of a link:
//!
//! - **issuer** ([`share_serve`](super::share_serve)): the writer's acts through
//!   [`ShareControl`], a paired holder's frames through [`ShareDoor`], and the feed it serves
//!   a holder from;
//! - **holder** ([`share_reader`](super::share_reader)): the one reader this daemon's writer
//!   opens on another host's link.
//!
//! The one switch is the operator's file setting `sharing.enabled`, read afresh with each act
//! and each frame. A host that finds it off ends every grant and closes its reader before it
//! answers, so turning it off is final whoever turned it off.
//!
//! Every grant is memory only. The host retires them all when the session is replaced
//! (`/clear`), and the issuer's own fence ends one whose session or pairing is gone, at the
//! next operation of any kind. The writer connection that minted a link is checked at the mint
//! only: closing that terminal does not end a link.
//!
//! The roster and the pairing files are read **before** the issuer's lock is taken: the
//! issuer sees a snapshot, so the lock is held for table edits only and `/clear` never waits
//! on a file lock another process holds.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle;

use super::protocol::{GrantRow, GrantState, ReaderEvent, ShareOutcome};
use super::server::{AttachServer, NOT_WRITER, ShareControl};
use super::share_dialogs::Dialogs;
use super::share_reader::Reader;
use super::share_serve::Serving;
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::peer_authority::{EffectivePeers, effective_peers};
use crate::adapters::rap::{AgentSigner, ConversationLink};
use crate::adapters::share::clock::{BoottimeClock, ShareClock, Tick};
use crate::adapters::share::door::ShareDoor;
use crate::adapters::share::issuer::{Ended, Issuer, IssuerWorld, MintRequest, RowState};
use crate::adapters::share::lane::ShareLane;
use crate::adapters::share::say::{ConversationSay, SayPort};
use crate::adapters::share::setting::{self, SettingRefusal};
use crate::adapters::share::{
    ACTIVE_ROLES, EndBody, EndReason, GrantOptions, LinkText, PrivateText, Role, RoleSet,
    SHARING_OFF, ShareFrame, ShareOp, ShareReply,
};
use crate::domain::clock::Clock;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    DeliveryMode, GrantId, SessionIncarnation, WriterLease,
};
use crate::domain::ports::PeerTransport;
use crate::domain::ports::conversation_delivery::GrantAuthority;
use crate::infrastructure::runtime::event_bus::RawEvent;

pub(super) const UNAVAILABLE: &str = "Sharing could not be read just now. Try again.";
const NO_CONFIG: &str =
    "The user configuration file cannot be located, so sharing cannot be changed.";

pub(super) fn refused(reason: &str) -> ShareOutcome {
    ShareOutcome::Refused {
        reason: reason.to_owned(),
    }
}

/// Where `sharing.enabled` is read and written.
pub(super) trait ShareSwitch: Send + Sync {
    /// The switch now. Blocking.
    fn enabled(&self) -> bool;
    /// Change it in the operator's own settings. Blocking.
    fn set(&self, on: bool, lease: &WriterLease) -> Result<(), String>;
}

/// The switch in the operator's user configuration file.
pub(super) struct FileSwitch {
    path: Option<PathBuf>,
}

impl FileSwitch {
    /// The daemon's user configuration file; with none, sharing stays off and cannot be set.
    pub(super) fn user() -> Self {
        Self {
            path: crate::infrastructure::paths::config_file_path().ok(),
        }
    }
}

impl ShareSwitch for FileSwitch {
    fn enabled(&self) -> bool {
        self.path.as_deref().is_some_and(setting::sharing_enabled)
    }

    fn set(&self, on: bool, lease: &WriterLease) -> Result<(), String> {
        let path = self.path.as_deref().ok_or_else(|| NO_CONFIG.to_owned())?;
        setting::set_sharing(path, on, lease)
            .map(|_| ())
            .map_err(|refusal: SettingRefusal| refusal.to_string())
    }
}

/// One host of the roster as the audience of a link: its name, its identity and the grant of
/// its pairing when it is a qualified one now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub alias: String,
    pub peer: PeerId,
    pub grant: Option<GrantId>,
}

/// The one paired host a link is for: the one `alias` names, or the only qualified pairing
/// when none is named.
pub(super) fn resolve_audience(rows: &[Row], alias: Option<&str>) -> Result<PeerId, String> {
    if let Some(alias) = alias {
        let mut named = rows.iter().filter(|row| row.alias == alias);
        return match (named.next(), named.next()) {
            (None, _) => Err("No paired host has that name.".to_owned()),
            (Some(_), Some(_)) => Err("More than one host has that name.".to_owned()),
            (Some(row), None) if row.grant.is_none() => {
                Err("That host is not paired with this one.".to_owned())
            }
            (Some(row), None) => Ok(row.peer.clone()),
        };
    }
    let mut paired: Vec<&Row> = rows.iter().filter(|row| row.grant.is_some()).collect();
    paired.sort_by(|a, b| a.alias.cmp(&b.alias));
    match paired.as_slice() {
        [] => Err("No host is paired with this one.".to_owned()),
        [only] => Ok(only.peer.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|row| row.alias.as_str()).collect();
            Err(format!(
                "Several hosts are paired. Name one: {}.",
                names.join(", ")
            ))
        }
    }
}

/// What a grant lives inside, as the daemon knows it: the receiver's current incarnation, the
/// workspace's pairing authority, and the pairings as the last read of the roster showed them.
pub(super) struct DaemonWorld {
    pub(super) server: Weak<AttachServer>,
    receiver: Arc<ConversationReceiver>,
    authority: Arc<dyn GrantAuthority>,
    workspace: PathBuf,
    paired: RwLock<Vec<Row>>,
}

impl DaemonWorld {
    /// Read the roster and every pairing in it, plus `extra` hosts that may not be in it, and
    /// keep what was qualified. Blocking, and never called with the issuer's lock held.
    fn refresh(&self, extra: &[PeerId]) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        if let EffectivePeers::Populated(found) = effective_peers(&self.workspace) {
            for row in found {
                if row.unresolved.is_some() {
                    continue;
                }
                if let Some(peer) = row.peer_id {
                    rows.push(Row {
                        alias: row.alias,
                        peer,
                        grant: None,
                    });
                }
            }
        }
        // Every host seen before is read again, so a pairing that ended is noticed, and a host
        // that is not in the roster file keeps the standing it was last read with.
        let seen: Vec<PeerId> = self
            .paired
            .read()
            .iter()
            .map(|row| row.peer.clone())
            .collect();
        for peer in extra.iter().chain(seen.iter()) {
            if !rows.iter().any(|row| row.peer == *peer) {
                rows.push(Row {
                    alias: peer.as_str().chars().take(8).collect(),
                    peer: peer.clone(),
                    grant: None,
                });
            }
        }
        for row in &mut rows {
            if let Some(qualified) = self.authority.qualified(&row.peer) {
                row.grant = Some(qualified.grant);
                row.alias = qualified.alias;
            }
        }
        *self.paired.write() = rows.clone();
        rows
    }

    /// The roster's name for `peer` as last read, or the start of its id.
    fn alias(&self, peer: &PeerId) -> String {
        self.paired
            .read()
            .iter()
            .find(|row| row.peer == *peer)
            .map_or_else(
                || peer.as_str().chars().take(8).collect(),
                |row| row.alias.clone(),
            )
    }

    pub(super) fn lease_live(&self, generation: u64) -> bool {
        <Self as IssuerWorld>::lease_live(self, generation)
    }
}

impl IssuerWorld for DaemonWorld {
    fn lease_live(&self, generation: u64) -> bool {
        self.server
            .upgrade()
            .is_some_and(|server| server.writer_lease_live(generation))
    }

    fn session(&self) -> SessionIncarnation {
        self.receiver.incarnation()
    }

    fn pairing(&self, peer: &PeerId) -> Option<GrantId> {
        self.paired
            .read()
            .iter()
            .find(|row| row.peer == *peer)
            .and_then(|row| row.grant.clone())
    }
}

/// Everything one host of links holds and its tasks share.
pub(super) struct Inner {
    pub(super) issuer: Mutex<Issuer>,
    pub(super) clock: BoottimeClock,
    pub(super) world: Arc<DaemonWorld>,
    pub(super) switch: Arc<dyn ShareSwitch>,
    roles: RoleSet,
    pub(super) lane: Arc<ShareLane>,
    pub(super) local: PeerId,
    /// The feed and holders this daemon serves as an issuer.
    pub(super) serving: tokio::sync::Mutex<Serving>,
    /// Links whose grants ended: their holders' feeds are dropped at the next chance.
    pub(super) pruned: Mutex<Vec<crate::adapters::share::LinkId>>,
    /// The one reader this daemon's writer has open on another host's link.
    pub(super) reader: Mutex<Option<Reader>>,
    /// The turn a stop can name now, as the control links were last told.
    pub(super) turn: Mutex<Option<u64>>,
    /// The dialogs offered to guest links and the answers they may still give.
    pub(super) dialogs: Mutex<Dialogs>,
    /// Where a reader's words go: the paired conversation, bound once at composition.
    pub(super) say: std::sync::OnceLock<Arc<dyn SayPort>>,
}

/// The one host of guest links of this daemon.
pub(super) struct ShareHost {
    pub(super) inner: Arc<Inner>,
}

impl Inner {
    /// Run `work` on the issuer, under its one lock, on a blocking worker. The roster and
    /// pairings are read first (with `extra` hosts), outside the lock; `work` returns what it
    /// made and the grants it ended. Grants any operation swept on its way end like any
    /// other: their holders are told. `None` when the worker died.
    pub(super) async fn with<R: Send + 'static>(
        self: &Arc<Self>,
        extra: Vec<PeerId>,
        work: impl FnOnce(&mut Issuer, Tick, &[Row]) -> (R, Vec<Ended>) + Send + 'static,
    ) -> Option<R> {
        let inner = Arc::clone(self);
        let done = tokio::task::spawn_blocking(move || {
            let rows = inner.world.refresh(&extra);
            let mut issuer = inner.issuer.lock();
            let (done, mut ended) = work(&mut issuer, inner.clock.now(), &rows);
            ended.extend(issuer.take_ended());
            drop(issuer);
            (done, ended)
        })
        .await
        .ok()?;
        let (done, ended) = done;
        self.ended(&ended);
        Some(done)
    }

    /// Whether sharing is on now, read afresh. Found off, every grant ends and the reader
    /// closes before the caller answers. Runs inside a [`Self::with`] closure.
    pub(super) fn live(&self, issuer: &mut Issuer) -> (bool, Vec<Ended>) {
        if self.switch.enabled() {
            return (true, Vec::new());
        }
        (false, issuer.fence_all(EndReason::SharingOff))
    }

    /// End every grant, for `why`. Synchronous and short: the one lock and a few table edits.
    pub(super) fn retire(self: &Arc<Self>, why: EndReason) {
        let ended = self.issuer.lock().fence_all(why);
        self.ended(&ended);
    }

    /// What is owed the holders of grants that ended: their served feeds are dropped and each
    /// holder that had claimed is sent the end, in its own words. The frames go from a task of
    /// their own: no caller waits on the network.
    pub(super) fn ended(self: &Arc<Self>, ended: &[Ended]) {
        if ended.is_empty() {
            return;
        }
        self.pruned.lock().extend(ended.iter().map(|e| e.link));
        let links: Vec<crate::adapters::share::LinkId> = ended.iter().map(|e| e.link).collect();
        self.dialogs_ended(&links);
        let tell: Vec<(PeerId, EndBody)> = ended
            .iter()
            .filter(|e| e.claimed)
            .map(|e| {
                (
                    e.audience.clone(),
                    EndBody {
                        link: e.link,
                        why: e.why,
                    },
                )
            })
            .collect();
        if tell.is_empty() {
            return;
        }
        let lane = Arc::clone(&self.lane);
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(async move {
                for (peer, body) in tell {
                    let _ = lane.deliver(&peer, ShareOp::End(body)).await;
                }
            });
        }
    }

    /// The server this host serves, while it lives.
    pub(super) fn server(&self) -> Option<Arc<AttachServer>> {
        self.world.server.upgrade()
    }

    fn roles(&self) -> Vec<Role> {
        [Role::View, Role::Control]
            .into_iter()
            .filter(|role| self.roles.contains(*role))
            .collect()
    }

    /// One grant as the writer's list shows it: the audience by its roster name, never a
    /// secret.
    fn grant_row(&self, row: &crate::adapters::share::issuer::GrantRow) -> GrantRow {
        let state = match row.state {
            RowState::Waiting { .. } => GrantState::Waiting,
            RowState::Held => GrantState::Active,
        };
        GrantRow {
            link_id: row.link.display_id(),
            role: row.role,
            dialogs: row.options.dialogs,
            audience: self.world.alias(&row.audience),
            state,
            age_ms: u64::try_from(row.age.as_millis()).unwrap_or(u64::MAX),
        }
    }

    async fn status(self: &Arc<Self>, conn: u64) -> ShareOutcome {
        let inner = Arc::clone(self);
        let status = self
            .with(Vec::new(), move |issuer, now, _| {
                let (enabled, ended) = inner.live(issuer);
                let grants = if enabled {
                    issuer
                        .list(now)
                        .iter()
                        .map(|row| inner.grant_row(row))
                        .collect()
                } else {
                    Vec::new()
                };
                ((enabled, grants), ended)
            })
            .await;
        let Some((enabled, grants)) = status else {
            return refused(UNAVAILABLE);
        };
        ShareOutcome::Status {
            enabled,
            roles: self.roles(),
            grants,
            reader: self.reader_state(conn),
        }
    }

    async fn enable(self: &Arc<Self>, on: bool, lease_generation: u64) -> ShareOutcome {
        let inner = Arc::clone(self);
        let changed = self
            .with(Vec::new(), move |issuer, _, _| {
                // Asked again immediately before the file is written.
                if !inner.world.lease_live(lease_generation) {
                    return (Err(NOT_WRITER.to_owned()), Vec::new());
                }
                if let Err(reason) = inner
                    .switch
                    .set(on, &WriterLease::authenticated(lease_generation))
                {
                    return (Err(reason), Vec::new());
                }
                if on {
                    (Ok(()), Vec::new())
                } else {
                    (Ok(()), issuer.fence_all(EndReason::SharingOff))
                }
            })
            .await;
        match changed {
            Some(Ok(())) => {
                if !on {
                    self.close_reader_for_off();
                }
                self.status(lease_generation).await
            }
            Some(Err(reason)) => refused(&reason),
            None => refused(UNAVAILABLE),
        }
    }

    async fn mint(
        self: &Arc<Self>,
        role: Role,
        dialogs: bool,
        audience: Option<String>,
        lease_generation: u64,
    ) -> ShareOutcome {
        let inner = Arc::clone(self);
        self.with(Vec::new(), move |issuer, now, rows| {
            let (on, ended) = inner.live(issuer);
            if !on {
                return (refused(SHARING_OFF), ended);
            }
            let audience = match resolve_audience(rows, audience.as_deref()) {
                Ok(peer) => peer,
                Err(reason) => return (refused(&reason), ended),
            };
            let request = MintRequest {
                role,
                options: GrantOptions { dialogs },
                audience,
                lease_generation,
            };
            let minted = match issuer.mint(request, now) {
                Ok(minted) => minted,
                Err(refusal) => return (refused(refusal.words()), ended),
            };
            let outcome = match issuer.list(now).iter().find(|row| row.link == minted.id) {
                Some(row) => ShareOutcome::Minted {
                    link: LinkText::new(&minted.link),
                    grant: inner.grant_row(row),
                },
                None => refused(UNAVAILABLE),
            };
            (outcome, ended)
        })
        .await
        .unwrap_or_else(|| refused(UNAVAILABLE))
    }

    async fn revoke(self: &Arc<Self>, link_id: &str, lease_generation: u64) -> ShareOutcome {
        let inner = Arc::clone(self);
        let link_id = link_id.to_owned();
        self.with(Vec::new(), move |issuer, now, _| {
            if !inner.world.lease_live(lease_generation) {
                return (refused(NOT_WRITER), Vec::new());
            }
            let rows = issuer.list(now);
            let mut found = rows.iter().filter(|row| row.link.display_id() == link_id);
            match (found.next(), found.next()) {
                (Some(row), None) => {
                    let ended = issuer.revoke(&row.link).into_iter().collect();
                    (ShareOutcome::Revoked { link_id }, ended)
                }
                (None, _) => (
                    refused("No link has that id. Open /share to see them."),
                    Vec::new(),
                ),
                (Some(_), Some(_)) => (refused("More than one link has that id."), Vec::new()),
            }
        })
        .await
        .unwrap_or_else(|| refused(UNAVAILABLE))
    }
}

#[async_trait]
impl ShareControl for ShareHost {
    async fn status(&self, conn: u64) -> ShareOutcome {
        self.inner.status(conn).await
    }

    async fn enable(&self, on: bool, lease_generation: u64) -> ShareOutcome {
        self.inner.enable(on, lease_generation).await
    }

    async fn mint(
        &self,
        role: Role,
        dialogs: bool,
        audience: Option<String>,
        lease_generation: u64,
    ) -> ShareOutcome {
        self.inner
            .mint(role, dialogs, audience, lease_generation)
            .await
    }

    async fn revoke(&self, link_id: &str, lease_generation: u64) -> ShareOutcome {
        self.inner.revoke(link_id, lease_generation).await
    }

    async fn open(&self, link: &LinkText, conn: u64) -> ShareOutcome {
        self.inner.open_reader(link, conn).await
    }

    async fn resume(&self, conn: u64) -> ShareOutcome {
        self.inner.resume_reader(conn)
    }

    async fn retry(&self, conn: u64) -> ShareOutcome {
        self.inner.retry_reader(conn)
    }

    async fn close(&self, conn: u64) -> ShareOutcome {
        self.inner.close_reader(conn)
    }

    async fn say(
        &self,
        text: &PrivateText,
        mode: DeliveryMode,
        say: u32,
        conn: u64,
    ) -> ShareOutcome {
        self.inner.say(text, mode, say, conn)
    }

    async fn stop(&self, turn: u64, conn: u64) -> ShareOutcome {
        self.inner.stop_turn(turn, conn)
    }

    async fn decide(
        &self,
        decision: super::protocol::GuestDecisionRef,
        outcome: crate::adapters::share::Decision,
        conn: u64,
    ) -> ShareOutcome {
        self.inner.decide_dialog(decision, outcome, conn)
    }

    async fn on_event(&self, event: &RawEvent) {
        self.inner.publish(event).await;
    }

    async fn reader_host(&self, lease_generation: u64) -> Option<String> {
        self.inner.reader_issuer(lease_generation)
    }

    async fn on_turn(&self, generation: Option<u64>) {
        self.inner.turn_changed(generation).await;
    }
}

#[async_trait]
impl ShareDoor for ShareHost {
    async fn enabled(&self) -> bool {
        let inner = Arc::clone(&self.inner);
        let on = self
            .inner
            .with(Vec::new(), move |issuer, _, _| inner.live(issuer))
            .await
            .unwrap_or(false);
        if !on {
            self.inner.close_reader_for_off();
        }
        on
    }

    async fn handle(&self, from: &PeerId, frame: ShareFrame) -> ShareReply {
        if frame.op.from_holder() {
            self.inner.serve(from, frame.op).await
        } else {
            self.inner.take_issuer_frame(from, frame.op)
        }
    }
}

/// What a composed host gives the ingress.
pub(super) struct Composed {
    pub local: PeerId,
    pub host: Arc<ShareHost>,
}

/// Build the host over `server`'s conversation session and bind it to the writer's surface
/// and to the session's replacement. `None` when the daemon has no conversation receiver:
/// links ride the paired conversation, so there is nothing to compose.
pub(super) fn compose(
    server: &Arc<AttachServer>,
    workspace: &std::path::Path,
    signer: AgentSigner,
    transport: Arc<dyn PeerTransport>,
    authority: Arc<dyn GrantAuthority>,
    link: Arc<ConversationLink>,
) -> Option<Composed> {
    let clock = crate::domain::clock::SystemClock::default();
    let wall: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || clock.wall_now_ms());
    let lane = Arc::new(ShareLane::new(
        signer.clone(),
        transport,
        wall,
        link.feeds(),
    ));
    let composed = compose_with(
        server,
        workspace,
        signer.identity().peer_id.clone(),
        authority,
        ACTIVE_ROLES,
        Arc::new(FileSwitch::user()),
        lane,
    )?;
    let port: Arc<dyn SayPort> = Arc::new(ConversationSay(link));
    let _ = composed.host.inner.say.set(port);
    Some(composed)
}

pub(super) fn compose_with(
    server: &Arc<AttachServer>,
    workspace: &std::path::Path,
    local: PeerId,
    authority: Arc<dyn GrantAuthority>,
    roles: RoleSet,
    switch: Arc<dyn ShareSwitch>,
    lane: Arc<ShareLane>,
) -> Option<Composed> {
    let (receiver, _) = server.conversation_receiver()?;
    let world = Arc::new(DaemonWorld {
        server: Arc::downgrade(server),
        receiver,
        authority,
        workspace: workspace.to_path_buf(),
        paired: RwLock::new(Vec::new()),
    });
    let inner = Arc::new(Inner {
        issuer: Mutex::new(Issuer::new(local.clone(), roles, world.clone())),
        clock: BoottimeClock,
        world,
        switch,
        roles,
        lane,
        local: local.clone(),
        serving: tokio::sync::Mutex::new(Serving::default()),
        pruned: Mutex::new(Vec::new()),
        reader: Mutex::new(None),
        turn: Mutex::new(None),
        dialogs: Mutex::new(Dialogs::default()),
        say: std::sync::OnceLock::new(),
    });
    let host = Arc::new(ShareHost { inner });
    if !server.bind_share(host.clone()) {
        tracing::warn!("guest links were already bound to this daemon");
    }
    if !server.bind_guest_dialogs(host.clone()) {
        tracing::warn!("guest dialogs were already bound to this daemon");
    }
    let retiring = Arc::downgrade(&host);
    let bound = server.bind_share_retired(Arc::new(move || {
        if let Some(host) = retiring.upgrade() {
            host.inner.retire(EndReason::SessionEnded);
        }
    }));
    if !bound {
        tracing::warn!("guest links were already told of session replacement");
    }
    Some(Composed { local, host })
}

/// The events a reader shows, sent in order to the writer connection that opened it.
pub(super) type Events = tokio::sync::mpsc::UnboundedSender<ReaderEvent>;

#[cfg(test)]
#[path = "share_compose_tests.rs"]
mod tests;
