//! The roster's composition in the daemon (Story 26.5): the status host, its front door, the
//! loop that sends and collects reports, and the roster's own clock.
//!
//! Beside a bound peer transport only. Status is off until the owner's user configuration
//! turns it on for a paired host and a named session (see `roster_status`); nothing is sent and
//! every frame is refused until then, and the roster still joins the facts that need no status.

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::roster_status::{StatusHost, StatusService};
use super::server::AttachServer;
use crate::adapters::rap::{
    AgentSigner, FeedLanes, StatusDoor, StatusLane, StatusOp, StatusReply, StatusSession,
};
use crate::adapters::share::clock::{BoottimeClock, ShareClock};
use crate::domain::clock::Clock;
use crate::domain::models::PeerId;
use crate::domain::ports::PeerTransport;

/// How often owed reports are found and sent.
const DUE_EVERY: Duration = Duration::from_secs(1);
/// How long one delivery may take before it is given up (and sent again with the next report).
const DELIVER_WITHIN: Duration = Duration::from_secs(10);

/// What the ingress binds.
pub(super) struct Composed {
    pub local: PeerId,
    pub door: Arc<dyn StatusDoor>,
}

fn paired(workspace: &Path, peer: &PeerId) -> bool {
    matches!(
        crate::adapters::peer_authority::standing(workspace, peer),
        crate::adapters::peer_authority::Standing::Pairing { .. }
    )
}

/// The session this host reports under: its workspace directory's name, or `main`.
fn session_name(workspace: &Path) -> StatusSession {
    let name: String = workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("main")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    StatusSession::parse(&name)
        .or_else(|_| StatusSession::parse("main"))
        .expect("`main` is a session name")
}

/// Compose the roster beside the peer transport: construct the status host over the owner's
/// configuration and the pairings, bind the roster to it, start the report loop and the roster
/// clock. `None` when the owner's configuration path cannot be resolved (the roster is still
/// bound, without status).
pub(super) fn compose(
    server: &Arc<AttachServer>,
    workspace: &Path,
    signer: AgentSigner,
    transport: Arc<dyn PeerTransport>,
    lanes: Arc<FeedLanes>,
    shutdown: tokio_util::sync::CancellationToken,
) -> Option<Composed> {
    let clock: Arc<dyn ShareClock> = Arc::new(BoottimeClock);
    let config = crate::infrastructure::paths::config_file_path().ok();
    let host = config.map(|config| {
        let root = workspace.to_path_buf();
        let ground = super::roster_status::ConfigGround::new(config, move |peer: &PeerId| {
            paired(&root, peer)
        });
        Arc::new(StatusHost::new(Arc::new(ground)))
    });
    let bound = server.bind_roster(workspace.to_path_buf(), host.clone(), Arc::clone(&clock));
    if !bound {
        tracing::warn!("the roster was already bound to this daemon");
    }
    AttachServer::spawn_roster_loop(server, shutdown.clone());
    let host = host?;
    let wall_clock = crate::domain::clock::SystemClock::default();
    let wall: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || wall_clock.wall_now_ms());
    let lane = StatusLane::new(signer.clone(), transport, wall, lanes);
    tokio::spawn(report_loop(
        Arc::downgrade(server),
        Arc::clone(&host),
        lane,
        Arc::clone(&clock),
        session_name(workspace),
        shutdown,
    ));
    let door: Arc<dyn StatusDoor> = Arc::new(StatusService::new(host, clock));
    Some(Composed {
        local: signer.identity().peer_id.clone(),
        door,
    })
}

/// Publish this host's own session state, find the frames owed (renewals, new subscriptions,
/// replacements, ends) and send them, handing each answer back to the host.
async fn report_loop(
    server: Weak<AttachServer>,
    host: Arc<StatusHost>,
    lane: StatusLane,
    clock: Arc<dyn ShareClock>,
    session: StatusSession,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let incarnation = {
        let mut bytes = [0u8; 8];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut bytes);
        u64::from_le_bytes(bytes)
    };
    let mut tick = tokio::time::interval(DUE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(server) = server.upgrade() else {
            return;
        };
        host.publish(
            session.clone(),
            incarnation,
            server.roster_session_summary().await,
        );
        let now = clock.now();
        let owed = {
            let host = Arc::clone(&host);
            tokio::task::spawn_blocking(move || host.due(now))
                .await
                .unwrap_or_default()
        };
        for outgoing in owed {
            deliver(&host, &lane, &clock, outgoing.to, outgoing.op).await;
        }
        server.refresh_roster().await;
    }
}

async fn deliver(
    host: &Arc<StatusHost>,
    lane: &StatusLane,
    clock: &Arc<dyn ShareClock>,
    to: PeerId,
    op: StatusOp,
) {
    let answered = tokio::time::timeout(DELIVER_WITHIN, lane.deliver(&to, op.clone())).await;
    let answer: Result<StatusReply, ()> = match answered {
        Ok(Ok(reply)) => Ok(reply),
        _ => Err(()),
    };
    match (op, answer) {
        (StatusOp::Subscribe(scope), Ok(reply)) => {
            let (host, now) = (Arc::clone(host), clock.now());
            let _ =
                tokio::task::spawn_blocking(move || host.snapshot(&to, &scope, reply, now)).await;
        }
        (StatusOp::Report(update), Ok(reply)) => {
            host.reported(&to, &update.session, update.epoch, reply);
        }
        (StatusOp::Report(update), Err(())) => host.unsent(&to, &update.session, update.epoch),
        _ => {}
    }
}
