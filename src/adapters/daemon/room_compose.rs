//! The daemon's composition of shared rooms over the peer transport (Story 28.1, slice 4).
//!
//! Default off. The room host exists on its own (the writer's `CreateRoom` binds it when the
//! daemon has a data directory), so a room can be created and kept with no peer transport at
//! all. This composition adds the network half, and only beside a bound transport: the link
//! that signs and sends a room frame, the authority that judges an arriving one, and the
//! handler that applies it. Without p2p, or without a transport, none of the three exists and
//! the ingress answers a room frame as it answers any kind it does not know.
//!
//! The join half (invite, answer, confirm; Story 28.1 slice 5) is built here too, over the
//! host's invite book and the workspace's promoted pairings, and bound to the host so the
//! writer's actions reach it. A host whose invite book cannot be read safely has no join half:
//! the join frames are refused and the writer's invite actions say no peer connection is set up.
//!
//! The one switch is the host's: the link and the authority both read it live, so turning
//! rooms off stops both with the next frame.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::peer_authority::{Pairings, Standing, standing};
use crate::adapters::rap::AgentSigner;
use crate::adapters::shared_room::{
    InviteBook, PairedGrant, PairedKeys, PairedRoutes, RoomAuthority, RoomHost, RoomJoin, RoomLink,
    RoomOps, RoomRoutes, RoomTransport, SEND_WAIT, StoreOps, StoreRoutes, Switch, SystemMonotonic,
};
use crate::domain::clock::SystemClock;
use crate::domain::models::PeerId;
use crate::infrastructure::runtime::peer_bridge::WorkspacePairedRoutes;

/// The promoted pairings of a workspace, as an invite needs them: the key and the relay the
/// grant agreed. Read from the files on every call; nothing is cached.
struct WorkspacePairings {
    workspace: PathBuf,
    routes: WorkspacePairedRoutes,
}

impl PairedRoutes for WorkspacePairings {
    fn paired_relay(&self, peer: &PeerId) -> Option<String> {
        self.routes.paired_relay(peer)
    }
}

impl PairedKeys for WorkspacePairings {
    fn paired(&self, peer: &PeerId) -> Option<PairedGrant> {
        let Standing::Pairing { tuple, .. } = standing(&self.workspace, peer) else {
            return None;
        };
        let grant = Pairings::for_workspace(&self.workspace)
            .grant(&tuple.ceremony)
            .ok()??;
        (grant.remote == peer.as_str()).then_some(PairedGrant {
            key: grant.key.0,
            relay: grant.relay,
        })
    }
}

/// What the daemon has to hand the composition.
pub(super) struct RoomsDeps {
    /// The one room host of this daemon, shared with the writer's door.
    pub host: Arc<RoomHost>,
}

/// What a composed room network half gives the ingress.
pub(super) struct Composed {
    pub local: PeerId,
    pub authority: Arc<dyn RoomAuthority>,
    pub ops: Arc<dyn RoomOps>,
}

/// Build the link, the authority and the handler, once, over `transport`.
pub(super) fn compose(
    deps: &RoomsDeps,
    workspace: &Path,
    transport: Arc<dyn RoomTransport>,
    signer: AgentSigner,
) -> Composed {
    let local = signer.identity().peer_id.clone();
    let authority: Arc<dyn RoomAuthority> = deps.host.clone();
    let switch: Switch = {
        let authority = Arc::clone(&authority);
        Arc::new(move || authority.enabled())
    };
    let pairings = Arc::new(WorkspacePairings {
        workspace: workspace.to_path_buf(),
        routes: WorkspacePairedRoutes::new(workspace.to_path_buf()),
    });
    let book = match InviteBook::open(deps.host.data_dir()) {
        Ok(book) => Some(Arc::new(book)),
        Err(error) => {
            tracing::warn!(%error, "shared rooms: the invite book is closed, so no invite is served");
            None
        }
    };
    let mut store_routes = StoreRoutes::new(Arc::clone(&deps.host), pairings.clone());
    if let Some(book) = &book {
        store_routes = store_routes.with_book(Arc::clone(book));
    }
    let routes: Arc<dyn RoomRoutes> = Arc::new(store_routes);
    let clock = Arc::new(SystemClock::default());
    let link = Arc::new(RoomLink::new(
        signer.clone(),
        transport,
        routes,
        switch,
        clock.clone(),
        SEND_WAIT,
    ));
    let mut store_ops = StoreOps::new(Arc::clone(&deps.host), Arc::clone(&link));
    if let Some(book) = book {
        let join = RoomJoin::new(
            Arc::clone(&deps.host),
            link,
            Arc::clone(&book),
            signer,
            pairings,
            Arc::new(SystemMonotonic),
            clock,
        );
        if !deps.host.bind_join(Arc::clone(&join), book) {
            tracing::warn!("shared rooms: a join half was already bound to this host");
        }
        // The loop holds the join half weakly: it ends when the composition is dropped.
        tokio::spawn(RoomJoin::run(Arc::downgrade(&join)));
        store_ops = store_ops.with_join(join);
    }
    let ops: Arc<dyn RoomOps> = Arc::new(store_ops);
    Composed {
        local,
        authority,
        ops,
    }
}

#[cfg(test)]
mod tests {
    use arc_swap::ArcSwap;
    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;
    use crate::adapters::rap::IdentityKeyStore;
    use crate::adapters::shared_room::{Budget, NewRoom, RoomRefusal, RoomRoute};
    use crate::domain::models::conversation_delivery::WriterLease;
    use crate::domain::models::{AgentEnvelope, AppConfig, FrameVerdict};
    use crate::domain::ports::PeerTransportError;

    /// A transport that must never be reached.
    struct Unreached;

    #[async_trait]
    impl RoomTransport for Unreached {
        async fn send_room(
            &self,
            _route: &RoomRoute,
            _envelope: AgentEnvelope<Value>,
        ) -> Result<FrameVerdict, PeerTransportError> {
            Err(PeerTransportError::Closed)
        }
    }

    fn tokens(count: u64) -> Budget {
        Budget {
            tokens: Some(count),
            cost_micros: None,
        }
    }

    fn rooms_config(enabled: bool) -> Arc<ArcSwap<AppConfig>> {
        let mut config = AppConfig::default();
        config.rooms.enabled = enabled;
        Arc::new(ArcSwap::from_pointee(config))
    }

    fn host(data: &Path, live: &Arc<ArcSwap<AppConfig>>) -> Arc<RoomHost> {
        Arc::new(RoomHost::new(
            data.to_path_buf(),
            Arc::clone(live),
            Arc::new(SystemClock::default()),
            Arc::new(|_| true),
        ))
    }

    fn new_room() -> NewRoom {
        NewRoom {
            session: "session-a".to_owned(),
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: tokens(10_000),
            own_limit: tokens(2_000),
        }
    }

    /// A host with no composition at all creates a room; composing the network half over it
    /// changes neither that nor the switch the host owns.
    #[tokio::test]
    async fn a_room_is_created_with_or_without_the_network_half_and_one_switch_governs_both() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let signer = IdentityKeyStore::new(data.path())
            .load_or_generate()
            .unwrap();
        let live = rooms_config(true);
        let host = host(data.path(), &live);

        host.create(&WriterLease::authenticated(1), new_room())
            .expect("a room is created with no transport composed");

        let composed = compose(
            &RoomsDeps {
                host: Arc::clone(&host),
            },
            workspace.path(),
            Arc::new(Unreached),
            signer.clone(),
        );
        assert_eq!(composed.local, signer.identity().peer_id);
        assert!(composed.authority.enabled());

        live.store(Arc::new({
            let mut config = AppConfig::default();
            config.rooms.enabled = false;
            config
        }));
        assert!(!composed.authority.enabled());
        assert_eq!(
            host.create(&WriterLease::authenticated(1), new_room())
                .unwrap_err(),
            RoomRefusal::RoomsOff,
            "the same switch refuses a creation"
        );
    }
}
