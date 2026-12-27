//! The operator's prior opt-in to the approval fallback (Story 28.5, unit F4).
//!
//! The fallback is off for every membership until its operator turns it on, and it is only in
//! force when two facts agree: this host's own switch in `local.json`, and the signed
//! `fallback_permission` the member wrote. The invite card can carry an explicit choice; it is
//! kept with the accepted answer and read once, when the join is confirmed, to write this
//! membership's first permission record. A rejoin, a rebind and a release start off again.

use super::local::RoomHost;
use super::object::{Actor, RoomId};
use super::object_approval::FallbackPermissionBody;
use super::profile::Kind;
use super::store::{Draft, StoreError};
use crate::adapters::rap::AgentSigner;

impl RoomHost {
    /// Turn the fallback on for the membership this host just joined: its own switch first,
    /// then the signed permission, which is this membership's first record. A room of a profile
    /// without the kind is left alone. A failure is logged and leaves the fallback off: the two
    /// facts then disagree, and the operator can turn it on in Actions.
    pub(super) fn enable_joined_fallback(&self, room: &RoomId, signer: &AgentSigner) {
        let at_ms = u64::try_from(self.now_ms()).unwrap_or_default();
        let done = self.with_room_mut(room, |store| {
            if !store.profile().has(Kind::FallbackPermission) {
                return Ok(());
            }
            let body = FallbackPermissionBody { on: true }
                .to_value()
                .map_err(StoreError::from)?;
            store.set_fallback_local(true)?;
            store.append_local(
                signer,
                Draft {
                    actor: Actor::Operator,
                    at_ms,
                    kind: Kind::FallbackPermission,
                    body,
                },
            )?;
            Ok(())
        });
        if let Err(error) = done {
            tracing::warn!(%error, "shared room: the fallback chosen on the invite was not enabled");
        }
    }
}
