//! The daemon's composition of guest links over the peer transport (Story 26.4, slice S1).
//!
//! Default off. Nothing here exists unless the daemon composed paired conversation (the
//! issuer lives inside the conversation session: its session, its pairing authority) and a
//! peer transport; then one [`ShareHost`] is built. It serves the issuer's side only: the
//! writer's acts through [`ShareControl`], and a paired holder's frames through [`ShareDoor`].
//! The one switch is the operator's file setting `sharing.enabled`, read afresh with each act
//! and each frame, so turning it off stops both with the next one.
//!
//! Every grant is memory only. The host retires them all when the session is replaced
//! (`/clear`), and the issuer's own fence ends one whose writer connection, session or
//! pairing is gone, at the next operation of any kind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use parking_lot::Mutex;

use super::protocol::{GrantRow, GrantState, ShareOutcome};
use super::server::{AttachServer, NOT_WRITER, ShareControl};
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::peer_authority::{AliasResolution, EffectivePeers, effective_peers};
use crate::adapters::share::clock::{BoottimeClock, ShareClock, Tick};
use crate::adapters::share::door::ShareDoor;
use crate::adapters::share::issuer::{
    CLAIM_WINDOW, ClaimDecision, Ended, Issuer, IssuerWorld, MintRequest, RowState,
};
use crate::adapters::share::setting::{self, SettingRefusal};
use crate::adapters::share::{
    ACTIVE_ROLES, EndReason, GrantOptions, LinkText, Role, RoleSet, SHARING_OFF, ShareFrame,
    ShareOp, ShareRefusal, ShareReply,
};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{GrantId, SessionIncarnation, WriterLease};
use crate::domain::ports::conversation_delivery::GrantAuthority;

const UNAVAILABLE: &str = "Sharing could not be read just now. Try again.";
const NO_CONFIG: &str =
    "The user configuration file cannot be located, so sharing cannot be changed.";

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

/// What a grant lives inside, as the daemon knows it: the writer lease of its attach server,
/// the receiver's current incarnation and the workspace's pairing authority.
struct DaemonWorld {
    server: Weak<AttachServer>,
    receiver: Arc<ConversationReceiver>,
    authority: Arc<dyn GrantAuthority>,
}

impl DaemonWorld {
    /// The roster's name for `peer`, or the start of its id when it holds no pairing now.
    fn alias(&self, peer: &PeerId) -> String {
        self.authority.qualified(peer).map_or_else(
            || peer.as_str().chars().take(8).collect(),
            |grant| grant.alias,
        )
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
        self.authority.qualified(peer).map(|grant| grant.grant)
    }
}

/// The one host of guest links of this daemon.
pub(super) struct ShareHost {
    issuer: Arc<Mutex<Issuer>>,
    clock: BoottimeClock,
    world: Arc<DaemonWorld>,
    switch: Arc<dyn ShareSwitch>,
    workspace: PathBuf,
    roles: RoleSet,
}

impl ShareHost {
    fn new(
        origin: PeerId,
        roles: RoleSet,
        world: Arc<DaemonWorld>,
        switch: Arc<dyn ShareSwitch>,
        workspace: PathBuf,
    ) -> Self {
        Self {
            issuer: Arc::new(Mutex::new(Issuer::new(origin, roles, world.clone()))),
            clock: BoottimeClock,
            world,
            switch,
            workspace,
            roles,
        }
    }

    /// Run `work` on the issuer, under its one lock, on a blocking worker: the issuer reads
    /// the pairing files and the lease through the world. `None` when the worker died.
    async fn with<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Issuer, Tick) -> R + Send + 'static,
    ) -> Option<R> {
        let issuer = Arc::clone(&self.issuer);
        let clock = self.clock;
        tokio::task::spawn_blocking(move || {
            let mut issuer = issuer.lock();
            work(&mut issuer, clock.now())
        })
        .await
        .ok()
    }

    /// End every grant, for `why`. Synchronous and short: the one lock and a few table edits.
    pub(super) fn retire(&self, why: EndReason) {
        let ended = self.issuer.lock().fence_all(why);
        Self::ended(&ended);
    }

    /// What is owed the holders of grants that ended. No grant can be claimed in this slice
    /// (no role is switched on, so nothing is ever minted), so there is no holder to tell;
    /// the End frame to a claimed holder is sent from here when a role is on.
    fn ended(ended: &[Ended]) {
        let claimed = ended.iter().filter(|ended| ended.claimed).count();
        tracing::debug!(ended = ended.len(), claimed, "guest links ended");
    }
}

fn refused(reason: &str) -> ShareOutcome {
    ShareOutcome::Refused {
        reason: reason.to_owned(),
    }
}

/// The roles `set` switches on, in the order a person reads them.
fn roles_of(set: RoleSet) -> Vec<Role> {
    [Role::View, Role::Control]
        .into_iter()
        .filter(|role| set.contains(*role))
        .collect()
}

/// One grant as the writer's list shows it: the audience by its roster name, never a secret.
fn grant_row(row: &crate::adapters::share::issuer::GrantRow, world: &DaemonWorld) -> GrantRow {
    let (state, age_ms) = match row.state {
        RowState::Waiting { left } => (
            GrantState::Waiting,
            CLAIM_WINDOW
                .saturating_sub(left)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        ),
        RowState::Held => (GrantState::Active, 0),
    };
    GrantRow {
        link_id: row.link.display_id(),
        role: row.role,
        dialogs: row.options.dialogs,
        audience: world.alias(&row.audience),
        state,
        age_ms,
    }
}

/// The one paired host a link is for: the one `alias` names, or the only qualified pairing
/// when none is named. Blocking.
fn resolve_audience(
    workspace: &Path,
    alias: Option<&str>,
    authority: &dyn GrantAuthority,
) -> Result<PeerId, String> {
    if let Some(alias) = alias {
        return match crate::adapters::peer_authority::resolve_alias(workspace, alias) {
            AliasResolution::Peer(peer) => Ok(peer),
            AliasResolution::UnknownAlias => Err("No paired host has that name.".to_owned()),
            AliasResolution::Unpinned | AliasResolution::Unresolved(_) => {
                Err("That host cannot be used right now.".to_owned())
            }
        };
    }
    let EffectivePeers::Populated(rows) = effective_peers(workspace) else {
        return Err("No host is paired with this one.".to_owned());
    };
    let mut named: Vec<(String, PeerId)> = rows
        .into_iter()
        .filter(|row| row.unresolved.is_none())
        .filter_map(|row| row.peer_id.map(|peer| (row.alias, peer)))
        .filter(|(_, peer)| authority.qualified(peer).is_some())
        .collect();
    named.sort();
    match named.len() {
        0 => Err("No host is paired with this one.".to_owned()),
        1 => Ok(named.remove(0).1),
        _ => {
            let names: Vec<&str> = named.iter().map(|(alias, _)| alias.as_str()).collect();
            Err(format!(
                "Several hosts are paired. Name one: {}.",
                names.join(", ")
            ))
        }
    }
}

#[async_trait]
impl ShareControl for ShareHost {
    async fn status(&self) -> ShareOutcome {
        let (switch, world, roles) = (self.switch.clone(), self.world.clone(), self.roles);
        self.with(move |issuer, now| ShareOutcome::Status {
            enabled: switch.enabled(),
            roles: roles_of(roles),
            grants: issuer
                .list(now)
                .iter()
                .map(|row| grant_row(row, &world))
                .collect(),
            reader: None,
        })
        .await
        .unwrap_or_else(|| refused(UNAVAILABLE))
    }

    async fn enable(&self, on: bool, lease_generation: u64) -> ShareOutcome {
        let (switch, world) = (self.switch.clone(), self.world.clone());
        let changed = self
            .with(move |issuer, _| {
                // Asked again immediately before the file is written.
                if !world.lease_live(lease_generation) {
                    return Err(NOT_WRITER.to_owned());
                }
                switch.set(on, &WriterLease::authenticated(lease_generation))?;
                Ok(if on {
                    Vec::new()
                } else {
                    issuer.fence_all(EndReason::SharingOff)
                })
            })
            .await;
        match changed {
            Some(Ok(ended)) => {
                Self::ended(&ended);
                self.status().await
            }
            Some(Err(reason)) => refused(&reason),
            None => refused(UNAVAILABLE),
        }
    }

    async fn mint(
        &self,
        role: Role,
        dialogs: bool,
        audience: Option<String>,
        lease_generation: u64,
    ) -> ShareOutcome {
        let (switch, world, workspace) = (
            self.switch.clone(),
            self.world.clone(),
            self.workspace.clone(),
        );
        self.with(move |issuer, now| {
            if !switch.enabled() {
                return refused(SHARING_OFF);
            }
            let audience =
                match resolve_audience(&workspace, audience.as_deref(), world.authority.as_ref()) {
                    Ok(peer) => peer,
                    Err(reason) => return refused(&reason),
                };
            let request = MintRequest {
                role,
                options: GrantOptions { dialogs },
                audience,
                lease_generation,
            };
            let minted = match issuer.mint(request, now) {
                Ok(minted) => minted,
                Err(refusal) => return refused(refusal.words()),
            };
            match issuer.list(now).iter().find(|row| row.link == minted.id) {
                Some(row) => ShareOutcome::Minted {
                    link: LinkText::new(&minted.link),
                    grant: grant_row(row, &world),
                },
                None => refused(UNAVAILABLE),
            }
        })
        .await
        .unwrap_or_else(|| refused(UNAVAILABLE))
    }

    async fn revoke(&self, link_id: &str, lease_generation: u64) -> ShareOutcome {
        let (world, link_id) = (self.world.clone(), link_id.to_owned());
        let done = self
            .with(move |issuer, now| {
                if !world.lease_live(lease_generation) {
                    return (refused(NOT_WRITER), None);
                }
                let rows = issuer.list(now);
                let mut found = rows.iter().filter(|row| row.link.display_id() == link_id);
                match (found.next(), found.next()) {
                    (Some(row), None) => {
                        (ShareOutcome::Revoked { link_id }, issuer.revoke(&row.link))
                    }
                    (None, _) => (
                        refused("No link has that id. Open /share to see them."),
                        None,
                    ),
                    (Some(_), Some(_)) => (refused("More than one link has that id."), None),
                }
            })
            .await;
        match done {
            Some((outcome, ended)) => {
                Self::ended(ended.as_slice());
                outcome
            }
            None => refused(UNAVAILABLE),
        }
    }
}

#[async_trait]
impl ShareDoor for ShareHost {
    async fn enabled(&self) -> bool {
        let switch = self.switch.clone();
        tokio::task::spawn_blocking(move || switch.enabled())
            .await
            .unwrap_or(false)
    }

    async fn handle(&self, from: &PeerId, frame: ShareFrame) -> ShareReply {
        // The holder's side of a link speaks; the issuer's own frames are never taken.
        if !frame.op.from_holder() {
            return ShareReply::Refused(ShareRefusal::NotPermitted);
        }
        let from = from.clone();
        let judged = self
            .with(move |issuer, now| match frame.op {
                ShareOp::Claim(body) => decided(issuer.claim(&from, &body, now)),
                ShareOp::Resume(body) => decided(issuer.resume(&from, &body)),
                ShareOp::Revoke(body) => match issuer.revoke_as_holder(&from, &body) {
                    Ok(ended) => (ShareReply::Accepted, vec![ended]),
                    Err(refusal) => (ShareReply::Refused(refusal), Vec::new()),
                },
                // A pull, a stop and a decision are the holder's, checked as the holder's
                // before any effect; this slice serves none of them.
                ShareOp::Pull(body) => {
                    not_served(issuer.check(&from, &body.link, &body.proof, body.generation))
                }
                ShareOp::Stop(body) => {
                    not_served(issuer.check(&from, &body.link, &body.proof, body.generation))
                }
                ShareOp::Decide(body) => {
                    not_served(issuer.check(&from, &body.link, &body.proof, body.generation))
                }
                ShareOp::Chunk(_)
                | ShareOp::Delta(_)
                | ShareOp::Counts(_)
                | ShareOp::Offer(_)
                | ShareOp::End(_) => (ShareReply::Refused(ShareRefusal::NotPermitted), Vec::new()),
            })
            .await;
        match judged {
            Some((reply, ended)) => {
                Self::ended(&ended);
                reply
            }
            None => ShareReply::Refused(ShareRefusal::Off),
        }
    }
}

fn decided(decision: ClaimDecision) -> (ShareReply, Vec<Ended>) {
    let reply = match decision {
        ClaimDecision::Accepted(_) => ShareReply::Accepted,
        ClaimDecision::Refused(refusal) => ShareReply::Refused(refusal),
    };
    (reply, Vec::new())
}

/// The answer to an operation of a bound holder that this slice does not serve: its own
/// refusal when it is not the holder, `NotPermitted` when it is.
fn not_served<T>(checked: Result<T, ShareRefusal>) -> (ShareReply, Vec<Ended>) {
    let refusal = checked.err().unwrap_or(ShareRefusal::NotPermitted);
    (ShareReply::Refused(refusal), Vec::new())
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
    workspace: &Path,
    local: PeerId,
    authority: Arc<dyn GrantAuthority>,
) -> Option<Composed> {
    compose_with(
        server,
        workspace,
        local,
        authority,
        ACTIVE_ROLES,
        Arc::new(FileSwitch::user()),
    )
}

fn compose_with(
    server: &Arc<AttachServer>,
    workspace: &Path,
    local: PeerId,
    authority: Arc<dyn GrantAuthority>,
    roles: RoleSet,
    switch: Arc<dyn ShareSwitch>,
) -> Option<Composed> {
    let (receiver, _) = server.conversation_receiver()?;
    let world = Arc::new(DaemonWorld {
        server: Arc::downgrade(server),
        receiver,
        authority,
    });
    let host = Arc::new(ShareHost::new(
        local.clone(),
        roles,
        world,
        switch,
        workspace.to_path_buf(),
    ));
    if !server.bind_share(host.clone()) {
        tracing::warn!("guest links were already bound to this daemon");
    }
    let retiring = Arc::downgrade(&host);
    let bound = server.bind_share_retired(Arc::new(move || {
        if let Some(host) = retiring.upgrade() {
            host.retire(EndReason::SessionEnded);
        }
    }));
    if !bound {
        tracing::warn!("guest links were already told of session replacement");
    }
    Some(Composed { local, host })
}

#[cfg(test)]
#[path = "share_compose_tests.rs"]
mod tests;
