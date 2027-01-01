//! Items, takes and contributions on the host (Story 28.3, AD-2801, ADR-28-3-02).
//!
//! The operator's side (post items, release, close a discussion, choose an item's mediator) is
//! judged in [`RoomHost::apply`] with the other writer actions; the helpers here build those
//! entries. The agent's side is [`RoomHost::agent_work`]: no writer lease, the agent's tool
//! calls it, and the host judges everything on its own copy under the store lock, as
//! [`RoomHost::agent_say`] does. The refusals are the host's own, named before anything is
//! signed; the fold judges the same rules again on every host.
//!
//! A contribution is a marker, never the body: the producing host reads the product from the
//! artifact store, refuses it above [`MAX_PRODUCT_BYTES`] before any entry is made, derives
//! `touches` and `repo` itself, and signs the SHA-256 and size of the bytes it read. The body
//! stays on the producer until a member asks for it (see `fetch`).
//!
//! What a member can make arrive is bounded here: an item post holds at most
//! [`MAX_ITEMS_PER_POST`] items of 100-byte titles. Fetching a body, its bounds and its state
//! belong to the body store; this file only starts, cancels and reads through it.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::BodyRead;
use super::act::{Act, phase_refusal, write_refusal};
use super::act_bundle::bundle_body;
use super::act_stops::budget_reached;
use super::fold::{ConflictState, DiscussionState, EntryStatus, ItemState, Projection};
use super::local::{RoomHost, RoomRefusal, load_signer};
use super::object::{
    Actor, ContributionBody, DiscussionCloseBody, EntryHash, Hash32, ItemBody, ObjectError,
    ReleaseBody, RoomId, TakeBody, VerifiedEntry, check_label,
};
use super::object_decide::BundleRef;
use super::product::{MAX_PRODUCT_BYTES, Product, check_size, touched_paths};
use super::profile::{Kind, MAX_SUMMARY_BYTES, Profile};
use super::store::{Draft, RoomStore, StoreError};
use super::view::{RoomView, ViewAudience};
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{ArtifactId, PeerId};

/// Items one post may hold.
pub const MAX_ITEMS_PER_POST: usize = 16;
/// Bytes of an item title.
pub const MAX_ITEM_TITLE_BYTES: usize = 100;
/// Bytes of an item's domain label.
pub const MAX_ITEM_DOMAIN_BYTES: usize = 40;
/// The most of a body the door is given to read at once.
pub const MAX_READ_BYTES: usize = 64 * 1024;

/// One item the operator or the mediator's agent posts: the domain whose agents may take it and
/// a short title. Both are the author's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewItem {
    pub domain: String,
    pub title: String,
}

/// What this host's agent does about the room's work, through its tool. Never typed by the
/// operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentWork {
    /// Post an item (the room's or the item's mediator only).
    PostItem(NewItem),
    /// Take an open item of this agent's domain.
    Take { item: EntryHash },
    /// Post the marker of a product held in the artifact store.
    Contribute {
        item: EntryHash,
        artifact: ArtifactId,
        summary: String,
        product: Product,
        /// The two contributions of a conflict this one resolves (a candidate). The host checks
        /// that the room shows them as an open conflict; the model names them by label.
        resolves: Option<(EntryHash, EntryHash)>,
    },
    /// Post a bundle: the contributions that make up one feature, by reference (any current
    /// member's agent; it decides nothing).
    Bundle { refs: Vec<BundleRef> },
}

/// What a contribution carries besides its product, derived by the host and never named by the
/// model: it supersedes this author's own live contribution to the item (a fix replaces what it
/// fixes), and it resolves the pair of a conflict only when the room shows that pair open and
/// the item is one of the pair's. Below profile 6 nothing is linked, as before.
pub(super) fn links(
    projection: &Projection,
    me: &PeerId,
    item: &EntryHash,
    product: Product,
    pair: Option<(EntryHash, EntryHash)>,
) -> Result<(Option<EntryHash>, Vec<EntryHash>), RoomRefusal> {
    let decides =
        Profile::for_genesis(projection.version()).is_ok_and(|profile| profile.has(Kind::Decision));
    if !decides {
        return match pair {
            None => Ok((None, Vec::new())),
            Some(_) => Err(RoomRefusal::EntryRefused),
        };
    }
    // Like for like: a position replaces a position and work replaces work, and a candidate
    // replaces nothing of the pair it resolves (both originals stay live for the decision).
    let named = pair.map(|(first, second)| (first.min(second), first.max(second)));
    let supersedes = projection
        .contributions()
        .iter()
        .rev()
        .find(|found| {
            found.live
                && found.author == *me
                && found.item == *item
                && (found.product == Product::Position) == (product == Product::Position)
                && named.is_none_or(|(a, b)| found.entry != a && found.entry != b)
        })
        .map(|found| found.entry);
    let Some((a, b)) = named else {
        return Ok((supersedes, Vec::new()));
    };
    let open = projection
        .conflicts()
        .iter()
        .find(|found| found.a == a && found.b == b)
        .ok_or(RoomRefusal::UnknownEntry)?;
    if !matches!(
        open.state,
        ConflictState::Undecided | ConflictState::Candidate { .. }
    ) {
        return Err(RoomRefusal::EntryRefused);
    }
    let on_pair = projection
        .contributions()
        .iter()
        .any(|found| (found.entry == a || found.entry == b) && found.item == *item);
    if !on_pair {
        return Err(RoomRefusal::EntryRefused);
    }
    Ok((supersedes, vec![a, b]))
}

/// What a successful piece of agent work wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkReceipt {
    /// The entry written.
    pub entry: EntryHash,
    /// The item it is about; the entry itself for a posted item.
    pub item: EntryHash,
}

/// The item a message or entry is about, when its body names one (`item` is a hash string in
/// every body that has the field).
pub(super) fn body_item(entry: &VerifiedEntry) -> Option<EntryHash> {
    entry
        .entry()
        .body
        .get("item")
        .and_then(Value::as_str)
        .and_then(|text| EntryHash::parse(text).ok())
}

/// The item whose discussion a message answering `reply_to` belongs to: the item itself when
/// the message answers the `item` entry, else the item of the message it answers.
pub(super) fn discussion_of(
    store: &RoomStore,
    projection: &Projection,
    reply_to: Option<&EntryHash>,
) -> Option<EntryHash> {
    let reply = reply_to?;
    if projection.item(reply).is_some() {
        return Some(*reply);
    }
    store.set().get(reply).and_then(body_item)
}

/// A discussion that is closed takes no message.
pub(super) fn open_discussion(
    projection: &Projection,
    item: &EntryHash,
) -> Result<(), RoomRefusal> {
    match projection.item(item) {
        None => Err(RoomRefusal::ItemUnknown),
        Some(held) if matches!(held.discussion, DiscussionState::Open) => Ok(()),
        Some(_) => Err(RoomRefusal::DiscussionClosed),
    }
}

/// The limits of a new item that need no file.
pub(super) fn check_new_item(item: &NewItem) -> Result<(), RoomRefusal> {
    if item.title.len() > MAX_ITEM_TITLE_BYTES {
        return Err(RoomRefusal::TitleTooLong);
    }
    if check_label(&item.title, MAX_ITEM_TITLE_BYTES).is_err()
        || check_label(&item.domain, MAX_ITEM_DOMAIN_BYTES).is_err()
    {
        return Err(RoomRefusal::ItemTextInvalid);
    }
    Ok(())
}

/// The entry that releases `item`: only the member whose take stands may write it.
pub(super) fn release_parts(
    projection: &Projection,
    me: &PeerId,
    item: &EntryHash,
) -> Result<(Kind, Result<Value, ObjectError>), RoomRefusal> {
    let held = projection.item(item).ok_or(RoomRefusal::ItemUnknown)?;
    match &held.state {
        ItemState::Taken { holder, .. } if holder == me => {}
        _ => return Err(RoomRefusal::NotHolder),
    }
    Ok((Kind::Release, ReleaseBody { item: *item }.to_value()))
}

/// The entry that answers a proposal to close an item's discussion, or keeps it open: only the
/// one who opened the item writes it, and only while the discussion is open.
pub(super) fn close_parts(
    projection: &Projection,
    me: &PeerId,
    item: &EntryHash,
    proposal: Option<&EntryHash>,
    kept: bool,
) -> Result<(Kind, Result<Value, ObjectError>), RoomRefusal> {
    let held = projection.item(item).ok_or(RoomRefusal::ItemUnknown)?;
    if held.opener != *me {
        return Err(RoomRefusal::NotOpener);
    }
    if !matches!(held.discussion, DiscussionState::Open) {
        return Err(RoomRefusal::DiscussionClosed);
    }
    if let Some(proposal) = proposal
        && !projection
            .proposals()
            .iter()
            .any(|known| known.entry == *proposal)
    {
        return Err(RoomRefusal::UnknownDiscussion);
    }
    Ok((
        Kind::DiscussionClose,
        DiscussionCloseBody {
            item: *item,
            proposal: proposal.copied(),
            kept,
        }
        .to_value(),
    ))
}

/// The producer's sentence when a body is too large, with the size in it: `Not posted: the
/// body is 18 MB and the room takes up to 16 MB.` Sizes are rounded up to whole megabytes.
#[must_use]
pub fn product_notice(len: u64) -> String {
    const MB: u64 = 1024 * 1024;
    format!(
        "Not posted: the body is {} MB and the room takes up to {} MB.",
        len.div_ceil(MB),
        MAX_PRODUCT_BYTES / MB
    )
}

/// A product as the producer's host read it.
struct ReadProduct {
    bytes: Vec<u8>,
    content_hash: Hash32,
    size: u64,
    touches: Vec<String>,
    repo: String,
}

/// The root commit of the repository in `workspace`: what two hosts working on one project
/// share. Empty when there is none, so a workspace without git never conflicts.
fn repo_of(workspace: &std::path::Path) -> String {
    std::process::Command::new("git")
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.lines().next().map(|line| line.trim().to_owned()))
        .filter(|root| root.len() <= 64 && root.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_default()
}

fn check_summary(summary: &str) -> Result<(), RoomRefusal> {
    check_label(summary, MAX_SUMMARY_BYTES).map_err(|_| RoomRefusal::SummaryInvalid)
}

impl RoomHost {
    /// Post `items` as the operator, in order. The creator or the room's mediator only. The
    /// items are all judged first; once the first is written the rest are, so a store that
    /// fails midway leaves the ones before it, each a whole entry.
    pub(super) fn post_items(
        &self,
        store: &mut RoomStore,
        signer: &crate::adapters::rap::AgentSigner,
        projection: &Projection,
        creator: bool,
        items: &[NewItem],
    ) -> Result<(), Act> {
        let me = &signer.identity().peer_id;
        if !store.profile().has(Kind::Item) {
            return Err(RoomRefusal::EntryRefused.into());
        }
        if !(creator || projection.mediator() == me) {
            return Err(RoomRefusal::NotMediator.into());
        }
        if items.is_empty() || items.len() > MAX_ITEMS_PER_POST {
            return Err(RoomRefusal::TooManyItems.into());
        }
        for item in items {
            check_new_item(item)?;
        }
        for item in items {
            let body = ItemBody {
                domain: item.domain.clone(),
                title: item.title.clone(),
            }
            .to_value()
            .map_err(|_| RoomRefusal::Internal)?;
            let draft = Draft {
                actor: Actor::Operator,
                at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
                kind: Kind::Item,
                body,
            };
            match store.append_local(signer, draft) {
                Ok(_) => {}
                Err(StoreError::Stale) => return Err(Act::Stale),
                Err(error) => return Err(write_refusal(error).into()),
            }
        }
        Ok(())
    }

    /// This host's agent does `work` in the room bound to `session`, under its own member
    /// identity and as an agent. No writer lease: the agent's tool calls this. The product of a
    /// contribution is read first (and refused above 16 MB before any entry exists), then the
    /// room is judged and written under the store lock. Blocking: the artifact store is read
    /// from the calling thread, which must not be an async worker.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why nothing was written.
    pub fn agent_work(&self, session: &str, work: AgentWork) -> Result<WorkReceipt, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        if session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let product = match &work {
            AgentWork::PostItem(item) => {
                check_new_item(item)?;
                None
            }
            AgentWork::Take { .. } | AgentWork::Bundle { .. } => None,
            AgentWork::Contribute {
                artifact,
                summary,
                product,
                ..
            } => {
                check_summary(summary)?;
                Some(self.read_product(artifact, *product)?)
            }
        };
        let signer = load_signer(self.data_dir())?;
        let mut stores = self.stores.lock();
        let room = self.room_of(&stores, session)?;
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, &room)?;
            match self.work(store, &signer, &work, product.as_ref()) {
                Ok(receipt) => {
                    self.admission().invalidate();
                    self.room_changed(&room);
                    self.stops_after(store);
                    return Ok(receipt);
                }
                Err(Act::Refused(refusal)) => return Err(refusal),
                Err(Act::Stale) => {
                    stores.remove(&room);
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
    }

    /// Read a product from the artifact store, refuse it above the limit, and derive what the
    /// marker carries from the bytes.
    fn read_product(
        &self,
        artifact: &ArtifactId,
        product: Product,
    ) -> Result<ReadProduct, RoomRefusal> {
        let store = self.artifacts.get().ok_or(RoomRefusal::NoArtifactStore)?;
        let body = tokio::runtime::Handle::try_current()
            .map_err(|_| RoomRefusal::Internal)?
            .block_on(store.get(artifact))
            .map_err(|_| RoomRefusal::ArtifactUnreadable)?;
        let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
        if check_size(size).is_err() {
            // Nothing is posted; only this host's operator is told, and by how much.
            self.tell_operator(product_notice(size));
            return Err(RoomRefusal::ProductTooLarge);
        }
        let touches = if product == Product::Patch {
            touched_paths(&body).map_err(|_| RoomRefusal::ArtifactUnreadable)?
        } else {
            Vec::new()
        };
        let repo = self
            .workspace
            .get()
            .map(|workspace| repo_of(workspace))
            .unwrap_or_default();
        Ok(ReadProduct {
            content_hash: Hash32::of(&body),
            bytes: body,
            size,
            touches,
            repo,
        })
    }

    fn work(
        &self,
        store: &mut RoomStore,
        signer: &crate::adapters::rap::AgentSigner,
        work: &AgentWork,
        product: Option<&ReadProduct>,
    ) -> Result<WorkReceipt, Act> {
        let me = &signer.identity().peer_id;
        self.stops_in(store, signer)?;
        let projection = store.projection();
        let member = projection
            .current_member(me)
            .ok_or(RoomRefusal::NotCurrentMember)?;
        if !store.profile().has(Kind::Item) {
            return Err(RoomRefusal::EntryRefused.into());
        }
        if let Some(refusal) = phase_refusal(&projection) {
            return Err(refusal.into());
        }
        let (kind, body, item) = match work {
            AgentWork::Bundle { refs } => {
                if !store.profile().has(Kind::Bundle) {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                let body = bundle_body(&projection, me, refs)?;
                (Kind::Bundle, body.to_value(), None)
            }
            AgentWork::PostItem(new) => {
                if projection.mediator() != me {
                    return Err(RoomRefusal::NotMediator.into());
                }
                let body = ItemBody {
                    domain: new.domain.clone(),
                    title: new.title.clone(),
                }
                .to_value();
                (Kind::Item, body, None)
            }
            AgentWork::Take { item } => {
                // A room at its budget starts no work, whatever the discussions say.
                if budget_reached(&projection) {
                    return Err(RoomRefusal::BudgetStopped.into());
                }
                let held = projection.item(item).ok_or(RoomRefusal::ItemUnknown)?;
                if !matches!(held.state, ItemState::Open) {
                    return Err(RoomRefusal::ItemHeld.into());
                }
                if held.domain != member.descriptor.domain {
                    return Err(RoomRefusal::WrongDomain.into());
                }
                (Kind::Take, TakeBody { item: *item }.to_value(), Some(*item))
            }
            AgentWork::Contribute {
                item,
                summary,
                product: kind_of,
                resolves,
                ..
            } => {
                let held = projection.item(item).ok_or(RoomRefusal::ItemUnknown)?;
                let read = product.ok_or(RoomRefusal::Internal)?;
                let holds = matches!(
                    &held.state,
                    ItemState::Taken { holder, .. } | ItemState::Contributed { holder, .. }
                        if holder == me
                );
                if !holds {
                    // Anyone else may give a position, and only where a message of the
                    // discussion named them.
                    if *kind_of != Product::Position {
                        return Err(RoomRefusal::NotHolder.into());
                    }
                    // Every host voids a position on a closed discussion; this one does not
                    // sign what nothing will count, nor keep its body.
                    open_discussion(&projection, item)?;
                    let named = projection.posts().iter().any(|post| {
                        post.status == EntryStatus::Valid
                            && post.author != *me
                            && post.names.contains(me)
                            && store.set().get(&post.entry).and_then(body_item) == Some(*item)
                    });
                    if !named {
                        return Err(RoomRefusal::NotNamedHere.into());
                    }
                }
                // Refused before the body is kept: a refusal leaves no file behind.
                let (supersedes, resolves) = links(&projection, me, item, *kind_of, *resolves)?;
                // The body is kept under its hash before the marker exists, so that the first
                // member to read the marker can be served.
                let kept = self.keep_body(store.room(), &read.bytes)?;
                if kept != read.content_hash {
                    return Err(RoomRefusal::ArtifactUnreadable.into());
                }
                let body = ContributionBody {
                    item: *item,
                    content_hash: read.content_hash,
                    size: read.size,
                    summary: summary.clone(),
                    product: *kind_of,
                    touches: read.touches.clone(),
                    repo: read.repo.clone(),
                    supersedes,
                    resolves,
                }
                .to_value();
                (Kind::Contribution, body, Some(*item))
            }
        };
        let draft = Draft {
            actor: Actor::Agent,
            at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
            kind,
            body: body.map_err(|_| RoomRefusal::Internal)?,
        };
        match store.append_local(signer, draft) {
            Ok(entry) => {
                let entry = entry.hash();
                Ok(WorkReceipt {
                    entry,
                    item: item.unwrap_or(entry),
                })
            }
            Err(StoreError::Stale) => Err(Act::Stale),
            Err(error) => Err(write_refusal(error).into()),
        }
    }

    // ── bodies on the reading side ───────────────────────────────────────────────────────────

    /// Where the body of each contribution in `view` stands on this host: what the body store
    /// says (`Matches`, `Fetching`, or the cause a fetch ended with). The producer's own is
    /// `Matches` already.
    pub(super) fn with_bodies(&self, mut view: super::view::RoomView) -> super::view::RoomView {
        if view.contributions.is_empty() {
            return view;
        }
        let room = view.room;
        let markers: std::collections::HashMap<EntryHash, Hash32> = self
            .read_room(&room, |store| {
                store
                    .projected()
                    .contributions()
                    .iter()
                    .map(|contribution| (contribution.entry, contribution.content_hash))
                    .collect()
            })
            .unwrap_or_default();
        for contribution in &mut view.contributions {
            if contribution.author == view.you {
                continue;
            }
            if let Some(hash) = markers.get(&contribution.entry) {
                contribution.body = self.body_state(&room, hash, contribution.size);
            }
        }
        view
    }

    /// Start fetching the body of `contribution` from its producer, in the background, and
    /// answer with the room as it stands: `Fetching` until the fetch ends. The fetch itself, its
    /// bounds and its state are the body store's ([`Self::fetch_body`]).
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, or the contribution is not one of this room.
    pub fn start_fetch(
        self: &Arc<Self>,
        lease: &WriterLease,
        session: &str,
        contribution: &EntryHash,
    ) -> Result<RoomView, RoomRefusal> {
        self.still_open(lease)?;
        let room = self.room_of_session(session)?;
        // The marker is checked here, so that a refusal answers this frame and not the thread.
        self.read_room(&room, |store| {
            store
                .projected()
                .contributions()
                .iter()
                .any(|known| known.entry == *contribution)
        })?
        .then_some(())
        .ok_or(RoomRefusal::UnknownEntry)?;
        let this = Arc::clone(self);
        let entry = *contribution;
        tokio::task::spawn_blocking(move || {
            // The outcome is on the screen as the body's state; the thread has nobody to tell.
            let _ = this.fetch_body(&room, &entry);
            this.invites_changed();
        });
        // The begun fetch announces itself (`invites_changed`), so an open door re-reads the
        // room and sees it `Fetching`; this answer may come before the thread has begun.
        self.view_for(session, ViewAudience::Writer)
    }

    /// Stop waiting for the body of `contribution`: the screen goes back to `not fetched`.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, or the contribution is not one of this room.
    pub fn cancel_fetch(
        &self,
        lease: &WriterLease,
        session: &str,
        contribution: &EntryHash,
    ) -> Result<RoomView, RoomRefusal> {
        self.still_open(lease)?;
        let room = self.room_of_session(session)?;
        self.abort_fetch(&room, contribution)?;
        self.view_for(session, ViewAudience::Writer)
    }

    /// The verified body of `contribution` as text, at most [`MAX_READ_BYTES`]: what the reader
    /// shows.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, the contribution is not one of this room, or the
    /// body is not held here.
    pub fn read_contribution(
        &self,
        lease: &WriterLease,
        session: &str,
        contribution: &EntryHash,
    ) -> Result<BodyRead, RoomRefusal> {
        self.still_open(lease)?;
        let room = self.room_of_session(session)?;
        let hash = self
            .read_room(&room, |store| {
                store
                    .projected()
                    .contributions()
                    .iter()
                    .find(|known| known.entry == *contribution)
                    .map(|known| known.content_hash)
            })?
            .ok_or(RoomRefusal::UnknownEntry)?;
        self.read_body(&room, &hash, MAX_READ_BYTES)
    }

    fn room_of_session(&self, session: &str) -> Result<RoomId, RoomRefusal> {
        if session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let stores = self.stores.lock();
        self.room_of(&stores, session)
    }
}
