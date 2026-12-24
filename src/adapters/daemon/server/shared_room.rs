//! The writer's door to shared rooms (Story 28.1, AD-2808, AD-2812): `CreateRoom` and its
//! answer.
//!
//! Like the held-message frames, it is the current trusted-local read-write writer's alone,
//! judged at dispatch; the lease is asked once more by [`RoomHost::create`] immediately before
//! the room is written. The rooms switch is not read here: the host reads the effective
//! configuration on every call, so a switch turned off after startup refuses the next frame.
//! The store and key files are blocking, so the host runs on a blocking worker.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::CreateRoomOutcome;
use crate::adapters::shared_room::{Budget, LeaseProbe, NewRoom, RoomHost, RoomRefusal};
use crate::domain::models::conversation_delivery::WriterLease;

/// What a `CreateRoom` frame asks for; the session is the daemon's own, never the wire's.
pub(super) struct RoomAsk {
    pub(super) name: String,
    pub(super) topic: String,
    pub(super) budget: Budget,
    pub(super) own_limit: Budget,
}

impl AttachServer {
    /// Give the writer's `CreateRoom` a room store under `data_dir` (once). Binding creates,
    /// reads and lists nothing; with rooms off a frame is refused before any file is touched.
    pub fn bind_shared_rooms(&self, data_dir: PathBuf) -> bool {
        let host = RoomHost::new(
            data_dir,
            Arc::clone(&self.core.config),
            Arc::clone(&self.clock),
            self.lease_probe(),
        );
        self.shared_rooms.set(Arc::new(host)).is_ok()
    }

    /// [`Self::writer_lease_live`] for a blocking worker: the same two facts, held by clones
    /// of the counters, so the host can ask again at the moment it writes.
    pub(super) fn lease_probe(&self) -> LeaseProbe {
        let last_writer = Arc::clone(&self.last_writer_conn_id);
        let writers_gone = Arc::clone(&self.writers_gone);
        Arc::new(move |epoch| {
            last_writer.load(Ordering::SeqCst) == epoch
                && writers_gone.load(Ordering::SeqCst) < epoch
        })
    }

    /// One writer act: create the room for this session. Anyone but the current trusted-local
    /// read-write writer is refused before the host is asked.
    pub(super) async fn create_room(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        ask: RoomAsk,
    ) -> CreateRoomOutcome {
        let refused = |reason| CreateRoomOutcome::Refused { reason };
        if tier != ConnectionTier::TrustedLocal {
            return refused(RoomRefusal::NotTrustedLocal);
        }
        if mode != AttachMode::ReadWrite || !self.writer_lease_live(conn_id) {
            return refused(RoomRefusal::NotWriter);
        }
        let Some(host) = self.shared_rooms.get().cloned() else {
            return refused(RoomRefusal::Unavailable);
        };
        let session = self.conversation.lock().await.id.clone();
        let lease = WriterLease::authenticated(conn_id);
        let new = NewRoom {
            session,
            name: ask.name,
            topic: ask.topic,
            budget: ask.budget,
            own_limit: ask.own_limit,
        };
        match tokio::task::spawn_blocking(move || host.create(&lease, new)).await {
            Ok(Ok(view)) => CreateRoomOutcome::Created { view },
            Ok(Err(reason)) => refused(reason),
            Err(_) => refused(RoomRefusal::Internal),
        }
    }
}
