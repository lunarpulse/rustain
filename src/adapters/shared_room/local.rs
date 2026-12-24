//! Creating a room on this host (AD-2808, AD-2812; Story 28.1, slice 2 unit C).
//!
//! [`RoomHost::create`] is the one door through which a room comes into being: the daemon's
//! writer front door hands it a [`WriterLease`] and a [`NewRoom`], and it answers with the
//! [`RoomView`] of the room that now exists or with the single [`RoomRefusal`] that says why
//! none does. The call is blocking (key and store files); the daemon runs it on a blocking
//! worker.
//!
//! The order is the safety property. Everything that needs no file is judged first: the
//! trusted switch (read live from the effective configuration on every call), then the limits.
//! Only then is the host's peer identity key read, with the read-only loader that never
//! creates one, and the genesis entry signed with it. The writer lease is asked once more
//! immediately before the store writes, so a writer replaced while the entry was being signed
//! creates nothing. A refusal is a unit value with a fixed sentence: it never carries the
//! name, the topic or a path.

use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use super::object::{
    Actor, Budget, GenesisBody, MemberDescriptor, ObjectError, RoomId, UnsignedEntry,
    VerifiedEntry, sign_entry, verify_entry,
};
use super::profile::{Kind, MAX_NAME_BYTES, MAX_TOPIC_BYTES, Profile};
use super::store::{RoomStore, StoreError};
use crate::adapters::rap::{IdentityKeyStore, KeyStoreError};
use crate::domain::clock::Clock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, PeerId};
use crate::domain::services::pricing_resolver::lookup_pricing;

/// What this host declares about its agent in a room it creates. A later story lets the
/// operator choose; until then the descriptor is the same on every host, which also keeps a
/// declared name from carrying anything the operator did not type into the form.
const AGENT_NAME: &str = "rustain";
const AGENT_DOMAIN: &str = "general";
const OPERATOR_LABEL: &str = "operator";

/// Whether connection `epoch` is the writer *now*; asked at the moment the write commits.
pub type LeaseProbe = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// The room a writer asks for. `session` is the session this host binds the room to; the
/// daemon fills it from its own conversation, never from the wire.
#[derive(Clone, Debug)]
pub struct NewRoom {
    pub session: String,
    pub name: String,
    pub topic: String,
    pub budget: Budget,
    pub own_limit: Budget,
}

/// Why no room was created. Each variant is one fixed sentence ([`RoomRefusal::words`]); none
/// carries text the writer typed or a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomRefusal {
    /// The trusted rooms switch is off.
    RoomsOff,
    /// The asker is not a trusted-local connection.
    NotTrustedLocal,
    /// The asker is read-only or no longer holds the writer lease.
    NotWriter,
    /// This daemon has no room store bound.
    Unavailable,
    NameEmpty,
    NameTooLong,
    NameNotOneLine,
    TopicTooLong,
    TopicNotOneLine,
    BudgetNoDimension,
    BudgetZero,
    OwnLimitNoDimension,
    OwnLimitZero,
    /// A money dimension was asked for on a route without a usable price.
    MoneyUnpriced,
    /// The host has no peer identity key to sign with.
    NoIdentity,
    /// The host's identity key exists but cannot be read safely.
    IdentityUnreadable,
    /// This session has no identifier a room can be bound to.
    NoSession,
    /// This session is already bound to a room.
    AlreadyInRoom,
    /// Another change to the rooms holds the store.
    StoreBusy,
    /// The store could not write the room; nothing was created.
    StoreFailed,
    /// The entry could not be built or signed.
    Internal,
}

impl RoomRefusal {
    /// The sentence for the writer.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::RoomsOff => "Shared rooms are off on this host.",
            Self::NotTrustedLocal => "A room is created on this host's own writer surface only.",
            Self::NotWriter => "Read-only: writer permission lost.",
            Self::Unavailable => "This daemon holds no shared rooms.",
            Self::NameEmpty => "A room needs a name.",
            Self::NameTooLong => "The room name is longer than 40 bytes.",
            Self::NameNotOneLine => "The room name must be one line of plain text.",
            Self::TopicTooLong => "The room topic is longer than 100 bytes.",
            Self::TopicNotOneLine => "The room topic must be one line of plain text.",
            Self::BudgetNoDimension => "The room budget needs tokens or money.",
            Self::BudgetZero => "Each dimension of the room budget must be above zero.",
            Self::OwnLimitNoDimension => "Your own limit needs tokens or money.",
            Self::OwnLimitZero => "Each dimension of your own limit must be above zero.",
            Self::MoneyUnpriced => {
                "A money limit needs a model route with a price; set a token limit instead."
            }
            Self::NoIdentity => "This host has no peer identity yet, so it cannot sign a room.",
            Self::IdentityUnreadable => "This host's peer identity could not be read safely.",
            Self::NoSession => "This session has no identifier to bind a room to.",
            Self::AlreadyInRoom => "This session is already in a room.",
            Self::StoreBusy => "Another change to the rooms is in progress; try again.",
            Self::StoreFailed => "The room could not be stored; nothing was created.",
            Self::Internal => "The room could not be created.",
        }
    }
}

impl std::fmt::Display for RoomRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.words())
    }
}

/// One member of a room as the writer sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberView {
    pub peer: PeerId,
    pub agent_name: String,
    pub domain: String,
    pub operator_label: String,
    pub own_limit: Budget,
    pub creator: bool,
}

/// A room as the writer sees it. Slice 3 projects it from the whole record; a room that was
/// just created holds its creator alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomView {
    pub room: RoomId,
    pub name: String,
    pub topic: String,
    pub version: u16,
    pub budget: Budget,
    pub members: Vec<MemberView>,
}

impl RoomView {
    fn of_genesis(genesis: &VerifiedEntry) -> Result<Self, ObjectError> {
        let entry = genesis.entry();
        let body = GenesisBody::from_value(&entry.body, entry.v)?;
        Ok(Self {
            room: genesis.room_id(),
            name: body.name,
            topic: body.topic,
            version: entry.v,
            budget: body.budget,
            members: vec![MemberView {
                peer: entry.author.clone(),
                agent_name: body.creator.agent_name,
                domain: body.creator.domain,
                operator_label: body.creator.operator_label,
                own_limit: body.creator.own_limit,
                creator: true,
            }],
        })
    }
}

/// This host's rooms: where they live, the live switch, the clock and the writer lease probe.
pub struct RoomHost {
    data_dir: PathBuf,
    config: Arc<ArcSwap<AppConfig>>,
    clock: Arc<dyn Clock>,
    lease_live: LeaseProbe,
}

impl RoomHost {
    /// A host over `data_dir`. Nothing is created, read or listed until [`Self::create`] is
    /// asked and the switch in `config` is on.
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        config: Arc<ArcSwap<AppConfig>>,
        clock: Arc<dyn Clock>,
        lease_live: LeaseProbe,
    ) -> Self {
        Self {
            data_dir,
            config,
            clock,
            lease_live,
        }
    }

    /// Create a room for `new.session` and return its view. Blocking.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why no room was created.
    pub fn create(&self, lease: &WriterLease, new: NewRoom) -> Result<RoomView, RoomRefusal> {
        {
            let config = self.config.load();
            if !config.rooms.enabled {
                return Err(RoomRefusal::RoomsOff);
            }
            check_limits(&new, &config)?;
        }
        if new.session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let signer = IdentityKeyStore::new(&self.data_dir)
            .load_checked()
            .map_err(|error| match error {
                KeyStoreError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
                    RoomRefusal::NoIdentity
                }
                _ => RoomRefusal::IdentityUnreadable,
            })?;
        let creator = MemberDescriptor {
            agent_name: AGENT_NAME.to_owned(),
            domain: AGENT_DOMAIN.to_owned(),
            operator_label: OPERATOR_LABEL.to_owned(),
            home_relay: None,
            own_limit: new.own_limit,
            supported_versions: (1..=Profile::HIGHEST_VERSION).collect(),
        };
        let body = GenesisBody {
            name: new.name,
            topic: new.topic,
            budget: new.budget,
            creator,
        }
        .to_value()
        .map_err(|_| RoomRefusal::Internal)?;
        let signed = sign_entry(
            &signer,
            UnsignedEntry {
                v: Profile::HIGHEST_VERSION,
                room: None,
                author: signer.identity().peer_id.clone(),
                membership: None,
                seq: 0,
                prev: None,
                deps: Vec::new(),
                actor: Actor::Operator,
                at_ms: u64::try_from(self.clock.wall_now_ms()).unwrap_or_default(),
                kind: Kind::Genesis,
                body,
            },
        )
        .map_err(|_| RoomRefusal::Internal)?;
        let genesis = verify_entry(signed.as_bytes()).map_err(|_| RoomRefusal::Internal)?;
        let view = RoomView::of_genesis(&genesis).map_err(|_| RoomRefusal::Internal)?;
        // The last word: a writer that was replaced while the entry was signed creates nothing.
        if !(self.lease_live)(lease.epoch()) {
            return Err(RoomRefusal::NotWriter);
        }
        RoomStore::create(&self.data_dir, &new.session, &genesis).map_err(refusal_of)?;
        Ok(view)
    }
}

fn refusal_of(error: StoreError) -> RoomRefusal {
    match error {
        StoreError::AlreadyBound(_) | StoreError::RoomExists(_) => RoomRefusal::AlreadyInRoom,
        StoreError::BadSession => RoomRefusal::NoSession,
        StoreError::Busy(_) => RoomRefusal::StoreBusy,
        other => {
            // The host's own log may name the path; the writer's answer never does.
            tracing::warn!(error = %other, "shared room: the store refused the new room");
            RoomRefusal::StoreFailed
        }
    }
}

/// The limits that need no file: name 1 to 40 bytes, a one-line topic of at most 100 bytes,
/// and budgets with at least one positive dimension, money only on a priced route.
fn check_limits(new: &NewRoom, config: &AppConfig) -> Result<(), RoomRefusal> {
    if new.name.trim().is_empty() {
        return Err(RoomRefusal::NameEmpty);
    }
    if new.name.len() > MAX_NAME_BYTES {
        return Err(RoomRefusal::NameTooLong);
    }
    if new.name.chars().any(char::is_control) {
        return Err(RoomRefusal::NameNotOneLine);
    }
    if new.topic.len() > MAX_TOPIC_BYTES {
        return Err(RoomRefusal::TopicTooLong);
    }
    if new.topic.chars().any(char::is_control) {
        return Err(RoomRefusal::TopicNotOneLine);
    }
    check_budget(
        &new.budget,
        RoomRefusal::BudgetNoDimension,
        RoomRefusal::BudgetZero,
    )?;
    check_budget(
        &new.own_limit,
        RoomRefusal::OwnLimitNoDimension,
        RoomRefusal::OwnLimitZero,
    )?;
    let money = new.budget.cost_micros.is_some() || new.own_limit.cost_micros.is_some();
    if money && !route_is_priced(config) {
        return Err(RoomRefusal::MoneyUnpriced);
    }
    Ok(())
}

fn check_budget(budget: &Budget, empty: RoomRefusal, zero: RoomRefusal) -> Result<(), RoomRefusal> {
    if budget.tokens.is_none() && budget.cost_micros.is_none() {
        return Err(empty);
    }
    if budget.tokens == Some(0) || budget.cost_micros == Some(0) {
        return Err(zero);
    }
    Ok(())
}

/// Whether the route this host serves has a usable price: no price means no money limit,
/// never a free call (AD-2807). The route is the first enabled configured provider with its
/// model, else the configured model; a price keyed to that provider wins over the model's.
fn route_is_priced(config: &AppConfig) -> bool {
    let providers = &config.provider;
    let route = providers.iter().find(|(_, provider)| provider.enabled);
    let (model, own_key) = match route {
        Some((id, provider)) => (
            provider.model_id.as_str(),
            Some(format!("{id}/{}", provider.model_id)),
        ),
        None => (config.model.as_str(), None),
    };
    own_key
        .and_then(|key| config.pricing.get(&key))
        .or_else(|| lookup_pricing(&config.pricing, model))
        .is_some_and(|rate| {
            [rate.input_per_million, rate.output_per_million]
                .iter()
                .all(|per_million| per_million.is_finite() && *per_million >= 0.0)
        })
}
