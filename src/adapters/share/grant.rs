//! What a guest link may do, and what ends it (ADR-26-4-01 §1, §3).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::models::conversation_delivery::{GrantId, SessionIncarnation};

/// The role of one link. `Control` includes reading; the second right, deciding an ordinary
/// dialog, is an option of `Control` ([`GrantOptions`]), never a role of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    /// Read the session: the same Peer projection as everyone, counts, no input.
    View,
    /// Read, send text through the paired conversation, and stop the observed turn.
    Control,
}

impl Role {
    /// The word a person reads and the link's mint dialog offers.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Control => "control",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::View => 1,
            Self::Control => 2,
        }
    }
}

/// A set of roles. Small and `Copy` so that a constant can say which roles are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoleSet(u8);

impl RoleSet {
    pub const EMPTY: Self = Self(0);

    #[must_use]
    pub const fn with(self, role: Role) -> Self {
        Self(self.0 | role.bit())
    }

    #[must_use]
    pub const fn contains(self, role: Role) -> bool {
        self.0 & role.bit() != 0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// The roles a host advertises, mints and serves. Each is added in the slice whose witnesses
/// pass (View in S2, Control in S3; the dialogs option comes in S4); nothing is offered
/// before then.
pub const ACTIVE_ROLES: RoleSet = RoleSet::EMPTY.with(Role::View).with(Role::Control);

/// The options of a grant. Today one: whether the holder may decide an ordinary dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantOptions {
    pub dialogs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum GrantError {
    #[error("deciding a dialog needs the control role")]
    DialogsNeedControl,
}

impl GrantOptions {
    /// The options a `role` can carry: `dialogs` only with `Control`.
    pub fn for_role(role: Role, dialogs: bool) -> Result<Self, GrantError> {
        if dialogs && role != Role::Control {
            return Err(GrantError::DialogsNeedControl);
        }
        Ok(Self { dialogs })
    }
}

/// What a grant lives inside, captured when it is minted and compared again at every
/// operation and just before every effect. A grant outlives neither the session it was
/// minted in nor the pairing it was minted for. The writer connection that minted it is
/// checked at the mint only: closing that terminal does not end a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantFence {
    /// The attached writer connection of the issuing host that minted the grant
    /// (`writer_lease_live` reads it, at the mint).
    pub lease_generation: u64,
    pub session: SessionIncarnation,
    pub pairing: GrantId,
}
