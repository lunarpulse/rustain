//! The rooms switch behind the writer's door (Story 28.1, slice 7, AD-2812): read it, turn it on
//! or off, and say who decides when it cannot be turned.
//!
//! [`RoomHost::set_switch`] is the one operation. The writer lease is asked immediately before
//! the file is touched; [`set_rooms`] refuses a layer above the user file and, when turning
//! off, a current membership in any room of this data directory; only after the file is
//! durably written does the live configuration change, so a failed write leaves the host
//! exactly as it was. A refusal carries the layer or the room's declared name, never a path
//! out of the file or any text of it; the one path an answer carries is the operator's own
//! configuration file, and only for the writer.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::fold::{MemberState, Phase};
use super::local::{RoomHost, RoomRefusal, load_signer};
use super::object::RoomId;
use super::setting::{SettingRefusal, set_rooms};
use super::store::{ROOMS_DIR, RoomStore, check_dir_opt, judge};
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, RoomsSettingSource};

/// What a switch frame asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SwitchAction {
    /// Read the switch: the writer and a read-only mirror may.
    Get,
    /// Turn rooms on or off: the writer alone.
    Set { enable: bool },
}

/// The layer whose value is in force.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomsLayer {
    /// Nothing sets it: rooms are off.
    Default,
    /// The user configuration file.
    User,
    /// `--config-file`; the path is told to the writer only.
    ExplicitFile { path: Option<String> },
    /// `RUSTAIN_ROOMS__ENABLED`.
    Environment,
    /// `-c rooms.enabled=...`.
    Override,
}

impl RoomsLayer {
    fn of(source: &RoomsSettingSource, writer: bool) -> Self {
        match source {
            RoomsSettingSource::Default => Self::Default,
            RoomsSettingSource::User => Self::User,
            RoomsSettingSource::ExplicitFile(path) => Self::ExplicitFile {
                path: writer.then(|| path.display().to_string()),
            },
            RoomsSettingSource::Environment => Self::Environment,
            RoomsSettingSource::Override => Self::Override,
        }
    }
}

/// The switch as a surface reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomsSwitch {
    pub enabled: bool,
    pub layer: RoomsLayer,
    /// The user configuration file in force, on this daemon's host; the writer is told, a
    /// mirror is not.
    pub config_path: Option<String>,
}

/// Why the switch was not changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SwitchRefusal {
    /// The gate refused: not the writer, not trusted-local, or no host.
    Gate { reason: RoomRefusal },
    /// A layer above the user file decides; writing would change nothing.
    HigherLayer { layer: RoomsLayer },
    /// This session's agent is in the room; its declared name.
    InRoom { room: String },
    /// Another session's agent is in the room; its declared name.
    InOtherSession { room: String },
    /// The file could not be written; nothing changed. The path is empty when none could be
    /// resolved.
    NotSaved { config_path: String },
}

/// A room of this data directory in which this host's agent is a current member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomMembership {
    pub room: RoomId,
    pub name: String,
    pub session: String,
}

impl RoomHost {
    /// The switch as the live configuration reports it. `writer` decides whether the paths are
    /// told.
    #[must_use]
    pub fn rooms_switch(&self, writer: bool) -> RoomsSwitch {
        let config = self.config.load();
        RoomsSwitch {
            enabled: config.rooms.enabled,
            layer: RoomsLayer::of(&config.rooms_source, writer),
            config_path: writer
                .then(|| self.config_file().map(|path| path.display().to_string()))
                .flatten(),
        }
    }

    /// Every room of this data directory whose current member is this host's agent. Blocking.
    ///
    /// # Errors
    ///
    /// [`RoomRefusal::RoomUnreadable`] or the identity refusals when the answer cannot be
    /// established: the caller treats that as "a member exists".
    pub fn current_memberships(&self) -> Result<Vec<RoomMembership>, RoomRefusal> {
        let me = match load_signer(self.data_dir()) {
            Ok(signer) => signer.identity().peer_id.clone(),
            Err(RoomRefusal::NoIdentity) => return Ok(Vec::new()),
            Err(other) => return Err(other),
        };
        let rooms_dir = self.data_dir().join(ROOMS_DIR);
        let unreadable = |_| RoomRefusal::RoomUnreadable;
        if !check_dir_opt(&rooms_dir).map_err(unreadable)? {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&rooms_dir).map_err(|_| RoomRefusal::RoomUnreadable)? {
            let entry = entry.map_err(|_| RoomRefusal::RoomUnreadable)?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let Ok(room) = RoomId::parse(&name) else {
                continue;
            };
            let meta = entry.metadata().map_err(|_| RoomRefusal::RoomUnreadable)?;
            judge(&entry.path(), &meta, true).map_err(unreadable)?;
            let store = RoomStore::open_verified(self.data_dir(), &room).map_err(unreadable)?;
            let projection = store.projected();
            // An archived or ended room holds no session and does not keep rooms on.
            let member = matches!(projection.phase(), Phase::Active)
                && projection
                    .members()
                    .iter()
                    .any(|member| member.peer == me && member.state == MemberState::Current);
            if member {
                found.push(RoomMembership {
                    room,
                    name: projection.terms().0.name.clone(),
                    session: store.session().to_owned(),
                });
            }
        }
        Ok(found)
    }

    /// Turn rooms on or off for this account and answer the switch as it now stands.
    /// `session` is the daemon's own conversation. Blocking.
    ///
    /// The lease is asked immediately before the file is touched. The live configuration is
    /// replaced only after the file was written, so the next frame already sees the change.
    ///
    /// # Errors
    ///
    /// A [`SwitchRefusal`]; the file and the live configuration are unchanged.
    pub fn set_switch(
        &self,
        lease: &WriterLease,
        session: &str,
        enable: bool,
    ) -> Result<RoomsSwitch, SwitchRefusal> {
        let gate = |reason| SwitchRefusal::Gate { reason };
        if !(self.lease_live)(lease.epoch()) {
            return Err(gate(RoomRefusal::NotWriter));
        }
        let Some(config_path) = self.config_file() else {
            return Err(SwitchRefusal::NotSaved {
                config_path: String::new(),
            });
        };
        let effective = self.config.load().rooms_source.clone();
        let mut held = Ok(Vec::new());
        let outcome = set_rooms(&config_path, &effective, enable, || {
            held = self.current_memberships();
            !held.as_ref().is_ok_and(Vec::is_empty)
        });
        match outcome {
            Ok(source) => {
                self.adopt(enable, source);
                Ok(self.rooms_switch(true))
            }
            Err(SettingRefusal::HigherLayer(_)) => Err(SwitchRefusal::HigherLayer {
                layer: RoomsLayer::of(&effective, true),
            }),
            Err(SettingRefusal::MembershipCurrent) => match held {
                Err(reason) => Err(gate(reason)),
                Ok(rooms) => {
                    let this = rooms.iter().find(|room| room.session == session);
                    Err(match (this, rooms.first()) {
                        (Some(room), _) => SwitchRefusal::InRoom {
                            room: room.name.clone(),
                        },
                        (None, Some(room)) => SwitchRefusal::InOtherSession {
                            room: room.name.clone(),
                        },
                        (None, None) => gate(RoomRefusal::RoomUnreadable),
                    })
                }
            },
            Err(other) => {
                // The host's own log may name the step; the writer's answer never does.
                tracing::warn!(error = %other, "shared room: the rooms switch was not saved");
                Err(SwitchRefusal::NotSaved {
                    config_path: config_path.display().to_string(),
                })
            }
        }
    }

    /// Make the written value the live one: what a reload would resolve once no layer above
    /// the user file sets the key. The daemon keeps no configuration sources to re-resolve.
    fn adopt(&self, enable: bool, source: RoomsSettingSource) {
        self.config.rcu(|current| {
            let mut next = AppConfig::clone(current);
            next.rooms.enabled = enable;
            next.rooms_source = source.clone();
            Arc::new(next)
        });
        // The sync loop looks at the switch on every wake: on starts the exchange for the rooms
        // already stored, off ends its timers.
        self.record_changed();
    }

    fn config_file(&self) -> Option<std::path::PathBuf> {
        match self.config_path.get() {
            Some(path) => Some(path.clone()),
            None => crate::infrastructure::paths::config_file_path().ok(),
        }
    }

    /// Name the user configuration file the switch edits, once. Without it the operator's
    /// default location is used.
    pub fn bind_config_path(&self, path: &Path) -> bool {
        self.config_path.set(path.to_path_buf()).is_ok()
    }
}
