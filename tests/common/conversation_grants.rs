//! A scripted pairing authority for the 26.3 receiver tests: which grant (if any) a
//! peer stands at *now*. Tests flip it to revoke, replace or restore a pairing and
//! then drive the real receiver; the production authority is the workspace's typed
//! union decision (`WorkspaceGrantAuthority`).

use std::collections::HashMap;
use std::sync::Arc;

use rustain::domain::models::PeerId;
use rustain::domain::models::conversation_delivery::GrantId;
use rustain::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};

pub fn grant(name: &str) -> GrantId {
    GrantId::parse(name).expect("grant id")
}

pub struct Grants {
    default: GrantId,
    overrides: parking_lot::Mutex<HashMap<PeerId, Option<GrantId>>>,
}

impl Grants {
    /// Every peer stands at grant `g1` until told otherwise.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            default: grant("g1"),
            overrides: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    /// Set what `peer` stands at from now on (`None`: no qualified pairing).
    pub fn set(&self, peer: &PeerId, grant: Option<GrantId>) {
        self.overrides.lock().insert(peer.clone(), grant);
    }
}

impl GrantAuthority for Grants {
    fn qualified(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        let grant = match self.overrides.lock().get(peer) {
            Some(set) => set.clone(),
            None => Some(self.default.clone()),
        }?;
        Some(QualifiedGrant {
            alias: "peer".to_owned(),
            generation: 1,
            grant,
        })
    }
}
