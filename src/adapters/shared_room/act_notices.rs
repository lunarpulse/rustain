//! Telling this host's operator about stops, once (Story 28.6, unit 6).
//!
//! A notice is issued by the host when the record first shows a condition ([`standing_notices`]),
//! never by a screen painting it: a redraw, a reconnect or a replay tells nothing twice. The keys
//! of what was told are kept beside the room (`notices.json`, private to this host) and written
//! before the sentence is said, so a restart cannot say it again either. Only this host's own
//! operator is told, from this host's own view: the room's warning arrives on every operator's
//! host, an own limit's only on its owner's.

use std::collections::BTreeSet;

use super::act_stops::current_feed;
use super::local::{RoomHost, load_signer};
use super::profile::Kind;
use super::store::RoomStore;
use super::view_spend::standing_notices;
use crate::adapters::peer_authority::write_atomically;

const NOTICES_FILE: &str = "notices.json";

impl RoomHost {
    /// Tell the operator what the record shows of `store`'s room that was not told yet.
    pub(super) fn issue_notices(&self, store: &RoomStore) {
        if !store.profile().has(Kind::Spend) {
            return;
        }
        let Ok(signer) = load_signer(self.data_dir()) else {
            return;
        };
        let Some(feed) = current_feed(store, &signer.identity().peer_id) else {
            return;
        };
        let standing = standing_notices(store.projected(), &feed);
        if standing.is_empty() {
            return;
        }
        let path = self
            .data_dir()
            .join("shared-rooms")
            .join(store.room().to_hex())
            .join(NOTICES_FILE);
        let mut told: BTreeSet<String> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let fresh: Vec<_> = standing
            .iter()
            .filter(|notice| !told.contains(&notice.key()))
            .collect();
        if fresh.is_empty() {
            return;
        }
        told.extend(fresh.iter().map(|notice| notice.key()));
        let Ok(body) = serde_json::to_string(&told) else {
            return;
        };
        // Written first: a notice that could not be remembered is not said.
        if let Err(error) = write_atomically(&path, "notices", &body) {
            tracing::warn!(%error, "room: the notices told could not be kept");
            return;
        }
        let words: Vec<String> = fresh.iter().map(|notice| notice.words()).collect();
        self.tell_operator(words.join(" "));
    }
}
