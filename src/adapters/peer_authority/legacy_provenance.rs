//! The earlier shared-roster era's pin provenance, **read-only** (owner decision 46=A).
//!
//! Before pairing authority moved into the journal, a ceremony wrote its pin on the operator
//! roster and `p2p-provenance.json` recorded who owned each pin. Nothing writes that file
//! any more. The migration to journal-owned authority reads it to classify what a ceremony
//! left on the roster (a pin proved ceremony-only is removed, a pin the operator also owns
//! is kept, anything else is held for the operator) and, once every affected record is
//! resolved, removes it. Until then it stays exactly as it is.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::domain::services::pairing::AuthorityTuple;

/// The only format version this build can read.
const VERSION: u32 = 1;

/// The provenance file beside the roster at `config_path`.
#[must_use]
pub(crate) fn path_for(config_path: &Path) -> PathBuf {
    config_path.with_file_name("p2p-provenance.json")
}

/// Who owned one exact alias/key pin.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinOwners {
    pub(crate) alias: String,
    pub(crate) peer: String,
    /// The operator added, reaffirmed or inherited this pin.
    #[serde(default)]
    pub(crate) operator: bool,
    /// The pairings that wrote this pin, by exact authority tuple.
    #[serde(default)]
    pub(crate) ceremonies: Vec<AuthorityTuple>,
}

/// The file's content.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyProvenance {
    version: u32,
    initialized: bool,
    #[serde(default)]
    pins: Vec<PinOwners>,
}

impl LegacyProvenance {
    /// The owners of exactly this alias and key.
    #[must_use]
    pub(crate) fn owners(&self, alias: &str, peer: &str) -> Option<&PinOwners> {
        self.pins
            .iter()
            .find(|entry| entry.alias == alias && entry.peer == peer)
    }
}

/// What reading the file found.
#[derive(Debug, Clone)]
pub(crate) enum ProvenanceState {
    /// No file: nothing was ever recorded, or the migration already resolved it.
    Absent,
    /// The record.
    Present(LegacyProvenance),
    /// The file exists and cannot be read, or says something this build does not know.
    Unreadable(String),
}

/// Read the file at `path`.
#[must_use]
pub(crate) fn load(path: &Path) -> ProvenanceState {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ProvenanceState::Absent;
        }
        Err(error) => return ProvenanceState::Unreadable(error.to_string()),
    };
    match serde_json::from_str::<LegacyProvenance>(&text) {
        Ok(store) if store.version == VERSION && store.initialized => {
            ProvenanceState::Present(store)
        }
        Ok(store) => ProvenanceState::Unreadable(format!(
            "version {} (initialized: {}) is not one this build reads",
            store.version, store.initialized
        )),
        Err(error) => ProvenanceState::Unreadable(error.to_string()),
    }
}
