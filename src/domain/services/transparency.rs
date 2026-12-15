//! Transparency projection — the decision core behind every A2A disclosure
//! surface (Story 18.2, FR92/FR95, NFR62/63/67).
//!
//! # One journal, one fold
//!
//! `transparency.jsonl`, the `Ctrl+X, L` panel, `/team log` and
//! `rustain team log` all render the output of [`fold_transparency`] over the
//! canonical room journal. There is deliberately **no** second append-only
//! transparency log (ADR-17-CC-05): a file that logs independently of the
//! journal is a second source of truth to keep consistent, and the one that
//! drifts is the one nobody is looking at. The export is regenerated whole,
//! never appended, and nothing in the product ever reads it back.
//!
//! # Growth stance
//!
//! `transparency.jsonl` is the shape of `DF-CR-11-4a-2` — an unbounded
//! sidecar. Because it is *rendered whole* from the journal rather than
//! appended to, it inherits the journal's growth instead of compounding it:
//! there is exactly one thing to compact, and it is the journal. Journal
//! compaction is out of scope and un-owned — filed as
//! `DF-18-2-JOURNAL-GROWTH`, trigger *"first room journal exceeding N MB or
//! first operator report of a slow `/team log`"*.
//!
//! # Retraction forward-compatibility (NFR64, 18.3)
//!
//! If a transparency record is ever retracted, the retraction is an
//! **appended event**, never an edit or a delete of an existing line. The
//! journal is append-only; a surface that erased history would be the exact
//! thing an audit log exists to prevent. This paragraph reserves the shape so
//! 18.3 does not have to reopen a durable file format; no `Retracted` variant
//! ships here, because an unused variant proves nothing.
//!
//! # Structural replay scope (AC7, NFR63)
//!
//! What this substrate provides is **append-only, crash-safe, and structurally
//! replayable**: `flock`-serialized single-line appends, `fsync` before
//! acknowledgement, torn-tail repair, and a contiguous `seq` re-derived from
//! the durable tail on every append. It does not authenticate payloads or prove
//! their origin — there is no hash chain over `JournalEntry` and no signature
//! over a room record. See [`STRUCTURAL_REPLAY_CLAIM`] and
//! [`validate_replay_structure`].

use std::path::PathBuf;

use crate::domain::models::provenance::provenance_tags;
use crate::domain::models::{
    Direction, FrameRefusal, JournalEntry, JournalRecord, PeerAdmissionOutcome,
    PeerFrameAttemptOutcome, PeerId, PeerRail, RejectReason, RoomEvent, node_journal,
};

/// Longest disclosable free-text field rendered by any transparency surface.
///
/// Peer-influenced text reaches disk, a chat transcript and — via
/// `rustain team log` — a raw `println!`. Bounding it is not cosmetic: an
/// unbounded attacker-controlled identifier is the class 18.1b's review found
/// repeatedly.
pub const MAX_SUMMARY_BYTES: usize = 512;

/// Longest peer-supplied task/context identifier this instance will carry into
/// a transparency record. Mirrors the inbound `MAX_TASK_ID_BYTES` bound; the
/// outbound side had no equivalent before Story 18.2.
pub const MAX_PEER_ID_BYTES: usize = 256;

/// Appended when [`sanitize_disclosable`] drops bytes. Silent truncation is a
/// lie with good intentions (ADR R23) — the cut must be visible in the output.
pub const TRUNCATION_MARKER: &str = "…[truncated]";

/// The scoped structural-replay claim for every transparency surface (AC7,
/// NFR63).
///
/// It intentionally says nothing about payload or origin authentication: no
/// substrate in the product signs or hash-chains a `JournalEntry` today.
pub const STRUCTURAL_REPLAY_CLAIM: &str =
    "append-only, crash-safe, structurally replayable (not payload- or provenance-authenticated)";

/// Attribution honesty note (`DF-18-1-MTLS`). A peer identity is only as
/// trustworthy as the scheme that produced it: under a shared API key,
/// "peer X did this" means "someone holding X's key did this".
pub const ATTRIBUTION_CAVEAT: &str =
    "peer attribution is only as strong as the credential scheme that produced it";

/// What kind of decision a row records. Drives the glyph, never the colour
/// alone (monochrome rule).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransparencyKind {
    /// A task crossed the boundary and was admitted.
    Accepted,
    /// A task was refused, or a delegation came back refused.
    Rejected,
    /// This host durably recorded an outbound A2A task before submitting it.
    Dispatched,
    /// Admitted but parked on a human decision.
    AwaitingApproval,
    /// The peer asked for a task's status (first observation only).
    StatusQueried,
    /// Content was actually handed back to the peer.
    Disclosed,
    /// Operator granted durable consent to one authenticated sender.
    ConsentGranted,
    /// Operator revoked durable consent from one authenticated sender.
    ConsentRevoked,
    /// Operator granted a **room role** to a peer (Story 18.3a). Distinct
    /// from [`Self::ConsentGranted`]: a room role governs room edits, not
    /// message delivery.
    RoomRoleGranted,
    /// Operator withdrew a peer's room role. Distinct from
    /// [`Self::ConsentRevoked`] (standing delivery consent) and from FR158's
    /// trust-set revocation, which is [`Self::TransportAdmission`] carrying
    /// `PeerAdmissionOutcome::Revoked` (Story 18.4b). ⚠ Before 2026-08-14 this
    /// doc said that revocation was "Story 18.4's own variant"; cut 1 of 18.4
    /// shipped the transport substrate and authored no variant, so the sentence
    /// was false at HEAD until 18.4b authored one.
    RoomRoleRevoked,
    /// Operator changed one alias's standing in the **transport** allowlist
    /// `.rustain/p2p.json` — pinned, revoked, or an import refused
    /// (Story 18.4b, AC6).
    ///
    /// ⛔ Distinct from every consent and role kind above: this governs *who
    /// may reach this host at all*, not whether a message is delivered and not
    /// what a peer may edit. A journaled fact, never an enforcement claim.
    TransportAdmission,
    /// This host **sent** a frame to a peer, and what the peer said about it
    /// (Story 18.4d, AC5).
    ///
    /// ⛔ Distinct from [`Self::Accepted`] and [`Self::Rejected`], which record a
    /// decision *this* host made about someone else's work. This one records a
    /// decision the **remote** host made about ours, so collapsing it into those
    /// two would put two different subjects under one glyph. It is also distinct
    /// from [`Self::Disclosed`], which is result content handed back inside an
    /// A2A task rather than an addressed frame.
    ///
    /// The six touch points are paid: variant, glyph, wire label, the fold arm,
    /// the filter parse arm, and the fixtures.
    PeerFrameAttempted,
    /// Two irreconcilable heads were seen for one peer's Topic feed at one
    /// sequence (Story 18.4a, FR150-a).
    ///
    /// ⛔ Distinct from [`Self::Rejected`], which records that this host refused
    /// something: nothing is refused here. The row states that this host saw two
    /// claims about one feed position and they disagree — ⛔ never that the peer
    /// was excluded, that the divergence was adjudicated, or that either head is
    /// the true one. Detection and recording only.
    ///
    /// The six touch points are paid: variant, glyph, wire label, the fold arm,
    /// the filter parse arm, and this story's own coverage.
    PeerEquivocated,
    /// This host admitted handles from a peer's topic feed; no artifact body arrived.
    PeerTopicReceived,
    /// Recipient-owned durable item accepted from an inbound principal.
    RecipientItemReceived,
    /// Local human acknowledgement of a recipient-owned durable item.
    RecipientItemAcknowledged,
    /// The recipient disposed of their own copy of a durable item (FR165).
    ///
    /// ⛔ Distinct from [`Self::RecipientItemAcknowledged`]: acknowledgement is
    /// the operator taking an item on, removal is the operator disposing of
    /// it, and collapsing them would put two opposite acts under one glyph.
    ///
    /// The six touch points are paid: variant, glyph, wire label, the fold
    /// arm, the filter parse arm (and its valid-kinds string), and coverage.
    ///
    /// The `⊘` glyph's two-set waiver (it also appears in the ownership glyph
    /// set) is recorded on the `glyph()` arm below, directly beside the
    /// practice it departs from — read them together.
    RecipientItemRemoved,
    /// The **sender** retracted an item on this, the recipient's, host (Story
    /// 19.16d, FR94-b): a peer-triggered mark on an item it sent, written by
    /// the served `x-rustain-items/retract` verb.
    ///
    /// ⛔ Distinct from [`Self::RecipientItemRemoved`]: removal is the
    /// recipient disposing of their own copy, retraction is the sender marking
    /// their own content — opposite acts by opposite parties
    /// (`…addendum-team-messaging.md:116`, *"three acts … never collapsed"*).
    /// ⛔ And NOT the same-host `AutoResponseRetracted` omission: that one
    /// renders no row because `fold_transparency` overlays it onto a prior
    /// `Disclosed` row keyed on `target_seq`, and a recipient-item retract has
    /// neither — omitting this kind would make the retract invisible on every
    /// face.
    ///
    /// Touch points paid: this variant, `glyph()`, `label()`, the
    /// `transparency_row` arm, the `kind=` parse arm **and** its valid-kinds
    /// string, and coverage.
    RecipientItemRetracted,
    /// Story 19.18 — this host's operator answered a recipient item: a reply
    /// turn recorded on this, the ANSWERING, host. ⛔ Nothing was sent: the
    /// asker reads it by pulling the thread (`A2`).
    ///
    /// Touch points paid: this variant, `glyph()`, `label()`, the
    /// `transparency_row` arm, the `kind=` parse arm **and** its valid-kinds
    /// string, and the two glyph arrays in `tests/conformance.rs`.
    RecipientItemReplied,
    /// Story 19.18 `A13` — this host (the ASKER) received one peer-authored
    /// reply turn by reading a thread; recorded once per turn (FR95).
    /// ⛔ Distinct from [`Self::RecipientItemReplied`]: that is the answering
    /// host's own act, this is the asker's receipt of it.
    PeerReplyObserved,
    /// Interaction became visible in the audit spine before interruption routing.
    InteractionSurfaced,
    /// A batch of prior digest-tier interactions was shown to the operator.
    DigestFlushed,
    /// A record this build does not understand. Rendered, never dropped
    /// (UX-DR-ROOM-01).
    Unknown,
}

impl TransparencyKind {
    /// Monochrome-safe glyph. Always paired with [`Self::label`].
    #[must_use]
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Accepted => "✓",
            Self::Rejected => "✗",
            Self::AwaitingApproval => "⏸",
            Self::Dispatched => "↑",
            Self::StatusQueried => "?",
            Self::Disclosed => "⇢",
            Self::ConsentGranted => "+",
            Self::ConsentRevoked => "−",
            Self::RoomRoleGranted => "⊕",
            Self::RoomRoleRevoked => "⊖",
            // ⊙ is unused by every other kind and by the ownership glyph set
            // (`orchestration_glyph.rs`), which this story does not touch.
            Self::TransportAdmission => "⊙",
            // ↗ is unused by every other kind: outbound, and about a decision
            // made at the other end.
            Self::PeerFrameAttempted => "↗",
            // ≠ is unused by every other kind: two heads that do not reconcile.
            Self::PeerEquivocated => "≠",
            Self::PeerTopicReceived => "⇣",
            Self::RecipientItemReceived => "↓",
            Self::RecipientItemAcknowledged => "✓",
            // ⊘ is the sanctioned mark for a disposed thing (UX-DR-TM-01's
            // table lists it available and unused here; its shipped meaning
            // elsewhere is `Cancelled`). ⚠ Waiver, stated rather than
            // discovered: it does appear in the OWNERSHIP glyph set
            // (`orchestration_glyph.rs`), so it does not satisfy the two-set
            // practice the `⊙` comment above states. That practice is a code
            // comment, not a ratified rule; the ratified table sanctions `⊘`,
            // the ownership set never shares a cell with a transparency row,
            // and `●` is refused because its shipped meaning is *in flight*.
            Self::RecipientItemRemoved => "⊘",
            // ⇠ (U+21E0), ratified by the 2026-09-21 `/bmad-ux` pass
            // (`ux-Analysis-2026-09-21/DESIGN.md` § Do's and Don'ts): the
            // mirror of `⇢ disclosed`, because a retract is `Disclosed`'s
            // inverse in the shipped fold. Unused by every other kind and by
            // the ownership glyph set. ⛔ Never rendered without its label.
            Self::RecipientItemRetracted => "⇠",
            // ↩ / ↪ (Story 19.18) are unused by every other kind and by the
            // ownership glyph set: an answer written here, and an answer
            // received from a peer's thread.
            Self::RecipientItemReplied => "↩",
            Self::PeerReplyObserved => "↪",
            Self::InteractionSurfaced => "!",
            Self::DigestFlushed => "≋",
            // No wildcard: a kind added without a glyph must not quietly
            // render as the unknown dot (AD-1820 — nothing at all inside this
            // crate).
            Self::Unknown => "·",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "refused",
            Self::AwaitingApproval => "awaiting-approval",
            Self::Dispatched => "dispatched",
            Self::StatusQueried => "status-query",
            Self::Disclosed => "disclosed",
            Self::ConsentGranted => "consent-granted",
            Self::ConsentRevoked => "consent-revoked",
            Self::RoomRoleGranted => "room-role-granted",
            Self::RoomRoleRevoked => "room-role-revoked",
            Self::TransportAdmission => "transport-admission",
            Self::PeerFrameAttempted => "peer-frame",
            Self::PeerEquivocated => "peer-equivocated",
            Self::PeerTopicReceived => "topic-received",
            Self::RecipientItemReceived => "item-received",
            Self::RecipientItemAcknowledged => "item-acknowledged",
            Self::RecipientItemRemoved => "item-removed",
            Self::RecipientItemRetracted => "item-retracted",
            Self::RecipientItemReplied => "item-replied",
            Self::PeerReplyObserved => "reply-observed",
            Self::InteractionSurfaced => "surfaced",
            Self::DigestFlushed => "digest-flushed",
            // No wildcard: a kind added without a label must not print
            // `unknown` for a record this build authored.
            Self::Unknown => "unknown",
        }
    }
}

/// RAP acceptance is delivery only, never execution or a reply promise.
pub const RAP_ACCEPTED_SUMMARY: &str =
    "message delivered one way; no task runs and nothing is sent back";

/// One rendered transparency row. Every surface renders exactly this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransparencyRow {
    /// Journal sequence — the total order, and the row's stable identity.
    pub seq: u64,
    /// Wall-clock unix milliseconds, or `None` for a line journaled before
    /// Story 18.2. Renders as `—`, **never** as epoch zero.
    pub recorded_at_ms: Option<i64>,
    /// First appended retraction timestamp for this row, if any.
    pub retracted_at_ms: Option<i64>,
    pub direction: Direction,
    pub kind: TransparencyKind,
    /// Decision-time rail, only on accept/refuse rows; never inferred on replay.
    pub rail: Option<PeerRail>,
    /// The remote principal, or `—` when the record carries none.
    pub peer: String,
    /// A2A task correlation id when recoverable.
    pub task: Option<String>,
    /// Human-readable, already sanitized and length-capped.
    pub summary: String,
    /// Decision-time source snapshot; `None` only for non-interaction rows and
    /// journals written before this event family existed.
    pub provenance: Option<crate::domain::models::InteractionPolicySnapshot>,
    /// `true` only on a recipient-item retract row whose caller reached this
    /// host over a loopback bind, where every local caller is one principal
    /// (Story 19.16d, owner answer 2: the collapse disclosure is durable, not
    /// only a response body). Rendered by the JSONL export as an additive
    /// `principalCollapsed` key, emitted only when `true`. ⛔ A legibility
    /// statement about attribution, never a claim about who acted.
    pub principal_collapsed: bool,
}

impl TransparencyRow {
    /// Timestamp rendered for humans, or the explicit unknown marker.
    #[must_use]
    pub fn timestamp_label(&self) -> String {
        match self.recorded_at_ms {
            Some(ms) => format_unix_millis(ms),
            None => "—".to_owned(),
        }
    }

    /// One line, monochrome-safe, for the chat notice and the CLI.
    #[must_use]
    pub fn one_line(&self) -> String {
        let task = self.task.as_deref().unwrap_or("—");
        let retracted = self.retracted_at_ms.map_or_else(String::new, |ms| {
            format!(" [retracted {}]", format_unix_millis(ms))
        });
        let rail = self
            .rail
            .map_or_else(String::new, |rail| format!(" via {}", rail.label()));
        format!(
            "{} {} {} {}{} · peer {} · task {} · {}{}",
            self.direction.glyph(),
            self.direction.label(),
            self.kind.glyph(),
            self.kind.label(),
            rail,
            self.peer,
            task,
            self.summary,
            retracted
        )
    }
}

/// Strip C0/C1 control bytes and cap length, visibly.
///
/// # Why both halves, and why here
///
/// Peer-controlled text reaches three sinks: the room journal (disk), the chat
/// transcript (ratatui, which renders escapes as inert glyphs) and — new in
/// Story 18.2 — `rustain team log`'s `println!`, which is a genuine
/// terminal-escape-injection sink. Sanitizing at each render surface was
/// rejected: a fourth surface arrives in 18.3 and will be forgotten.
/// Sanitizing on write alone was also rejected: Story 18.1b already journaled
/// unsanitized records and those bytes are on disk today. So: strip on write
/// **and** on read, cap on both.
///
/// Legitimate content survives unchanged — RTL marks, combining marks, emoji
/// and CJK are all above U+009F and untouched.
#[must_use]
pub fn sanitize_disclosable(text: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut budget = max_bytes;
    let mut truncated = false;
    for ch in text.chars() {
        // C0 (incl. ESC, CR, LF, TAB), DEL, and C1 (U+0080..=U+009F). Newlines
        // go too: a transparency row is one line by contract, and a smuggled
        // newline is how a peer forges a second row.
        if ch.is_control() || ('\u{80}'..='\u{9f}').contains(&ch) {
            continue;
        }
        let width = ch.len_utf8();
        if width > budget {
            truncated = true;
            break;
        }
        budget -= width;
        out.push(ch);
    }
    if truncated {
        out.push_str(TRUNCATION_MARKER);
    }
    out
}

/// Project one journal line into a transparency row.
///
/// *Optional-finding* decision core (Story 18.0 idiom): `None` means "this
/// line is not a disclosable A2A interaction", which is the overwhelming
/// majority of a room journal. Effect-free, sync, no I/O, no clock.
///
/// Folds over [`JournalEntry`], **not** over `OrchestrationRoom`: the room
/// projection discards `AdmissionDeferred` entirely, so a room-backed viewer
/// would be blind to every pending-approval and status-query record.
#[must_use]
pub fn transparency_row(entry: &JournalEntry) -> Option<TransparencyRow> {
    let JournalRecord::Room(event) = &entry.record else {
        return None;
    };
    let recorded_at_ms = entry.has_timestamp().then_some(entry.recorded_at_ms);
    let provenance = match event {
        RoomEvent::PeerInteractionSurfaced { provenance, .. } => Some(provenance.clone()),
        _ => None,
    };
    let rail = match event {
        RoomEvent::RemoteEnvelopeAccepted { rail, .. }
        | RoomEvent::RemoteEnvelopeRejected { rail, .. } => *rail,
        _ => None,
    };
    let (kind, direction, peer, task, summary) = match event {
        RoomEvent::RemoteEnvelopeDispatched {
            peer,
            task,
            bytes,
            act,
            authorship,
            send_authorization,
            ..
        } => (
            TransparencyKind::Dispatched,
            Direction::Outbound,
            peer.as_str().to_owned(),
            task.clone(),
            match act {
                crate::domain::models::DispatchAct::Task => format!(
                    "task dispatched to peer ({bytes} bytes){}",
                    provenance_tags(*authorship, *send_authorization)
                ),
                // Story 19.16f `AC5(b)`: a retract is one outbound write of
                // its own, ⛔ never a second dispatch of the item's task.
                crate::domain::models::DispatchAct::ItemRetract { item } => {
                    format!("item retract sent to peer ({bytes} bytes) — item {item}")
                }
            },
        ),
        RoomEvent::RemoteEnvelopeAccepted {
            peer,
            node,
            direction,
            task,
            ..
        } => {
            let task = task
                .clone()
                .or_else(|| legacy_task_id_from_node(node.as_str()));
            (
                TransparencyKind::Accepted,
                *direction,
                peer.as_str().to_owned(),
                task,
                if rail == Some(PeerRail::Rap) {
                    RAP_ACCEPTED_SUMMARY
                } else {
                    "task accepted and executing"
                }
                .to_owned(),
            )
        }
        RoomEvent::RemoteEnvelopeRejected {
            peer,
            reason,
            direction,
            task,
            ..
        } => (
            TransparencyKind::Rejected,
            *direction,
            peer.as_str().to_owned(),
            task.clone(),
            reject_reason_summary(reason),
        ),
        RoomEvent::AdmissionDeferred { spoke, gate, .. } => {
            let (kind, task) = classify_a2a_gate(gate)?;
            let summary = match kind {
                TransparencyKind::StatusQueried => {
                    "peer queried task status (first observation)".to_owned()
                }
                _ => "task parked awaiting operator approval".to_owned(),
            };
            // Host-local admission records are inbound by construction: the
            // gate only exists because a peer asked this instance for
            // something.
            (kind, Direction::Inbound, spoke.clone(), Some(task), summary)
        }
        RoomEvent::PeerDisclosure {
            peer,
            node: _,
            task,
            disclosed_bytes,
            authorship,
            send_authorization,
        } => (
            TransparencyKind::Disclosed,
            Direction::Outbound,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            task.clone(),
            format!(
                "disclosed result to peer ({disclosed_bytes} bytes){}",
                provenance_tags(*authorship, *send_authorization)
            ),
        ),
        RoomEvent::PeerInteractionSurfaced {
            peer,
            task,
            notification,
            ..
        } => (
            TransparencyKind::InteractionSurfaced,
            Direction::Inbound,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            task.clone(),
            format!("peer interaction recorded · notification {notification}"),
        ),
        RoomEvent::PeerDigestFlushed { count, .. } => (
            TransparencyKind::DigestFlushed,
            Direction::Inbound,
            "—".to_owned(),
            None,
            format!("surfaced digest of {count} peer interactions"),
        ),
        RoomEvent::ConsentGranted { sender, .. } => (
            TransparencyKind::ConsentGranted,
            Direction::Unknown,
            sender
                .as_ref()
                .map(|sender| sender.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            None,
            "operator granted durable sender consent".to_owned(),
        ),
        RoomEvent::ConsentRevoked { sender, .. } => (
            TransparencyKind::ConsentRevoked,
            Direction::Unknown,
            sender
                .as_ref()
                .map(|sender| sender.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            None,
            "operator revoked durable sender consent".to_owned(),
        ),
        // Journaled fact, not enforcement claim: the summary says what the
        // journal knows ("the operator granted role R at T"), never what the
        // peer can or cannot now do (`addendum` OPEN-DR-3).
        RoomEvent::RoomRoleGranted { peer, role, .. } => (
            TransparencyKind::RoomRoleGranted,
            Direction::Unknown,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            None,
            format!("operator granted room role '{}'", role.label()),
        ),
        RoomEvent::RoomRoleRevoked { peer, .. } => (
            TransparencyKind::RoomRoleRevoked,
            Direction::Unknown,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "unknown-peer".to_owned()),
            None,
            "operator revoked room role".to_owned(),
        ),
        // Story 18.4b, AC6 — the variant DOES render, decided rather than
        // defaulted. The three withdrawal facts above are operator acts about
        // one named peer, and this is the fourth; leaving it out would have made
        // `/team log` silent about the only one of the four that governs
        // reachability, and `peer list` no longer showing an alias is not a
        // record of when or why it stopped. The six touch points are paid:
        // variant, glyph, wire label, this arm, the filter parse arm, and the
        // fixtures in `tests/conformance_transparency.rs`.
        //
        // Journaled fact, never an enforcement claim: the summary says what the
        // operator did, never that a connection closed or a key rotated.
        RoomEvent::PeerAdmissionRecorded {
            alias,
            peer,
            outcome,
            ..
        } => (
            TransparencyKind::TransportAdmission,
            Direction::Unknown,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                // ⛔ Not "unknown-peer": an entry with no pinned key admits
                // nobody, which is a known state rather than a missing one.
                .unwrap_or_else(|| "—".to_owned()),
            None,
            transport_admission_summary(alias, *outcome),
        ),
        // Story 18.4d (AC5) — the sender's half of one frame. This is the only
        // row in the log whose decision was made by the **other** host, which is
        // exactly why gate 18 cross-checks it against the receiver's own row.
        RoomEvent::PeerFrameAttempted {
            peer,
            correlation,
            bytes,
            outcome,
            refusal,
        } => (
            TransparencyKind::PeerFrameAttempted,
            Direction::Outbound,
            peer.as_str().to_owned(),
            Some(correlation.clone()),
            peer_frame_summary(*outcome, *refusal, *bytes),
        ),
        // Story 18.4a (AC4, FR150-a) — two irreconcilable heads for one feed
        // position. ⚠ This arm is **not compile-forced**: the match below ends
        // in `_ => return None`, so a new variant that omits it silently
        // vanishes from `/team log` rather than failing the build.
        //
        // The row renders, decided rather than defaulted: an operator whose host
        // saw a peer contradict itself must be able to see that it happened and
        // when. ⛔ The summary states the observation only — never that the peer
        // was excluded, that a head was adjudicated true, or that anything was
        // enforced. Nothing was.
        //
        // `peer` is the advertiser; the summary names the `issuer` whose feed
        // diverged, because the two are frequently different identities and
        // collapsing them would make the cross-peer case unreadable.
        RoomEvent::PeerEquivocated {
            peer,
            issuer,
            topic,
            sequence,
            ..
        } => (
            TransparencyKind::PeerEquivocated,
            Direction::Inbound,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "—".to_owned()),
            Some(topic.clone()),
            peer_equivocation_summary(issuer.as_ref(), *sequence),
        ),
        RoomEvent::PeerTopicHandlesReceived {
            peer,
            topic,
            sequence,
            artifacts,
        } => (
            TransparencyKind::PeerTopicReceived,
            Direction::Inbound,
            peer.as_ref()
                .map(|peer| peer.as_str().to_owned())
                .unwrap_or_else(|| "—".to_owned()),
            Some(topic.clone()),
            peer_topic_received_summary(artifacts, *sequence),
        ),
        // ⛔ The summary does NOT quote `content`. A transparency LEDGER
        // records that an interaction happened, not its payload: the row
        // already carries the host-minted item id, the host-derived peer
        // pseudonym, the direction and the kind, and quoting 120 bytes of
        // peer-supplied text here is what made "remove my copy" remove
        // nothing the operator can see — the same string is read by the CLI,
        // the `--json` envelope, the TUI panel, its detail pane and the
        // panel's search key. Cutting it here scrubs all of them at source.
        // The stored arrival alias is the only peer-chosen display text:
        // sanitized and bounded, never identity. Provenance tags are fixed
        // product strings selected from the recorded enums.
        RoomEvent::RecipientItemReceived {
            address,
            alias,
            authorship,
            send_authorization,
            ..
        } => (
            TransparencyKind::RecipientItemReceived,
            Direction::Inbound,
            item_principal_label(address.principal()),
            Some(address.item().as_str().to_owned()),
            format!(
                "recipient item received{}{}",
                alias
                    .as_deref()
                    .map(|value| format!(" from {}", sanitize_disclosable(value, 80)))
                    .unwrap_or_default(),
                provenance_tags(*authorship, *send_authorization)
            ),
        ),
        RoomEvent::RecipientItemRemoved { address } => (
            TransparencyKind::RecipientItemRemoved,
            Direction::Unknown,
            item_principal_label(address.principal()),
            Some(address.item().as_str().to_owned()),
            // ⛔ Never "deleted", "erased", "purged", "scrubbed" or "no copy
            // remains": the journal line keeps the content forever, and this
            // row states exactly what the act did.
            format!(
                "item {} removed — its content is no longer shown here",
                address.item().as_str()
            ),
        ),
        RoomEvent::RecipientItemAcknowledged { address, alias } => (
            TransparencyKind::RecipientItemAcknowledged,
            Direction::Unknown,
            item_principal_label(address.principal()),
            Some(address.item().as_str().to_owned()),
            format!(
                "recipient item{} acknowledged",
                alias
                    .as_deref()
                    .map(|value| format!(" from {}", sanitize_disclosable(value, 80)))
                    .unwrap_or_default()
            ),
        ),
        // Story 19.16d `AC5(a)` — the recipient's own authoritative row for a
        // cross-host retract. ⛔ NOT the `AutoResponseRetracted` omission just
        // below: that one is sound only because `fold_transparency` overlays
        // it onto a prior `Disclosed` row keyed on `target_seq`, and a
        // recipient-item retract has neither, so omitting this arm would make
        // it vanish from `/team log`, the `Ctrl+X, L` panel, `rustain team log`
        // and the `--json` export alike.
        //
        // Inbound, like `RecipientItemReceived`: the act arrived from the
        // peer. The summary is the ratified string (`ux-Analysis-2026-09-21`,
        // `EXPERIENCE.md` § Voice) and names the host-minted item id and the
        // act, ⛔ nothing else — zero peer-chosen bytes, and ⛔ never
        // "deleted", "erased", "purged", "scrubbed" or "no copy remains": the
        // item and its journal line both stand, marked.
        RoomEvent::RecipientItemRetracted { address, .. } => (
            TransparencyKind::RecipientItemRetracted,
            Direction::Inbound,
            item_principal_label(address.principal()),
            Some(address.item().as_str().to_owned()),
            format!("the sender retracted item {}", address.item().as_str()),
        ),
        // Story 19.18 — the answering host's own reply turn. ⛔ Not compile-
        // forced (the match ends in `_ => return None`), so without this arm
        // the turn would vanish from `/team log`. The summary names only
        // host-minted ids: ⛔ never the reply text, and ⛔ never "sent" or
        // "delivered" — nothing left this host (`A2`).
        RoomEvent::RecipientItemReplied {
            address,
            answers,
            authorship,
            send_authorization,
            ..
        } => (
            TransparencyKind::RecipientItemReplied,
            Direction::Unknown,
            item_principal_label(address.principal()),
            Some(answers.as_str().to_owned()),
            format!(
                "reply {} recorded for item {} — its sender sees it when they read the thread{}",
                address.turn().as_str(),
                answers.as_str(),
                provenance_tags(*authorship, *send_authorization)
            ),
        ),
        // Story 19.18 `A13` — the asker's receipt of one peer reply turn.
        // ⛔ The summary carries zero peer-chosen bytes: the turn id rides the
        // sanitized `task` field like every other peer correlation.
        RoomEvent::PeerReplyObserved { peer, turn, .. } => (
            TransparencyKind::PeerReplyObserved,
            Direction::Inbound,
            peer.as_str().to_owned(),
            Some(turn.clone()),
            "a peer's reply turn was received by reading its thread".to_owned(),
        ),
        // Retractions mutate the prior projected row in `fold_transparency`;
        // they never create a second visible row.
        RoomEvent::AutoResponseRetracted { .. } => return None,
        // Story 19.21 `C1` — sender-local send-action facts. Decided, not
        // defaulted: this build's `/team log` deliberately omits them (no new
        // transparency kind), and an older build reads the tag as
        // `Unrecognized`. They are not compile-forced by the trailing
        // `_ => return None`, so the omission is stated here.
        RoomEvent::TeamSendActionRecorded { .. } | RoomEvent::TeamSendRecipientSettled { .. } => {
            return None;
        }
        // Known private local custody is not a peer interaction or an unknown
        // record, including when the Visit reader is disabled.
        RoomEvent::VisitTurnRecorded { .. }
        | RoomEvent::VisitLinked { .. }
        | RoomEvent::LocalEngagement { .. }
        // An operator instruction's obligation that ended uncertain: private custody, no row.
        | RoomEvent::ObligationUncertain { .. } => return None,
        RoomEvent::Unrecognized => (
            TransparencyKind::Unknown,
            Direction::Unknown,
            "—".to_owned(),
            None,
            "unrecognised record — written by a newer build".to_owned(),
        ),
        // ⛔ Every remaining variant returns `None` here **by decision, not by
        // omission**: the transparency log is the peer-interaction surface, so
        // every variant with no peer is a local fact that does not belong in it
        // — node/wave/artifact/approval/patch lifecycle events, ticket events,
        // and `PeerDraftResolved`. The two groups most likely to tempt a future
        // author are called out below.
        //
        // `TicketAssigned` / `TicketResolved` (18.3a-b): a ticket is a local
        // agent→human fact. 17.5b, 18.2 and 18.3a all left it out.
        //
        // `PatchApplyStarted` / `PatchApplyResolved` (18.3a-d) and
        // `PatchApplyInspected` (18.3a-f): a workspace mutation and an
        // operator's report about one are **local** facts too — no peer sends,
        // receives or is named by them. ⚠ `PatchApplyInspected` is the one most
        // likely to tempt a future author, because it carries an `inspector`
        // and reads like an audit line. It is not: the field is **attribution,
        // never accountability** (`DF-18-3a-f-OPERATOR-SINGULARITY`), the
        // record is unsigned (`DF-18-2-AUTHENTICATED-JOURNAL`), and surfacing
        // it in the transparency log would imply exactly the evidentiary weight
        // `ADR-18-3a-d-01` D1 forbids claiming.
        //
        // The cost of changing any of this is the reason it is a decision: a
        // new `TransparencyKind` pays six touch points — the variant, `glyph()`,
        // `label()`, this arm, the `kind=` parse arm and its valid-kinds
        // string — plus a fixture that exercises it. ⚠ Corrected by Story
        // 19.16d: adding a kind does NOT by itself move the two `== 7` pins in
        // `tests/conformance_transparency.rs` — both pin the fixture JOURNAL,
        // so they move only when a fixture line is added deliberately.
        //
        // ⛔ `AutoResponseRetracted` above is an omission precedent ONLY for a
        // record the fold overlays onto an existing row. A record with no
        // overlay target that returns `None` here vanishes from every face.
        _ => return None,
    };
    let (retracted_at_ms, principal_collapsed) = match event {
        RoomEvent::RecipientItemRetracted {
            retracted_at_ms,
            principal_collapsed,
            ..
        } => (Some(*retracted_at_ms), *principal_collapsed),
        _ => (None, false),
    };
    Some(TransparencyRow {
        seq: entry.seq,
        recorded_at_ms,
        direction,
        rail,
        retracted_at_ms,
        kind,
        // The peer id is host-derived (a SHA-256 pseudonym), but sanitizing it
        // costs nothing and keeps the invariant "no row field is unsanitized".
        peer: sanitize_disclosable(&peer, MAX_PEER_ID_BYTES),
        task: task.map(|id| sanitize_disclosable(&id, MAX_PEER_ID_BYTES)),
        summary: sanitize_disclosable(&summary, MAX_SUMMARY_BYTES),
        provenance,
        principal_collapsed,
    })
}

pub(crate) fn item_principal_label(principal: &crate::domain::models::ItemPrincipal) -> String {
    match principal {
        crate::domain::models::ItemPrincipal::Rap(peer)
        | crate::domain::models::ItemPrincipal::A2aPseudonym(peer) => peer.as_str().to_owned(),
        // Story 19.18d `OQ1` = A — a bound row renders the pin's `PeerId`
        // exactly as a `Rap` row does; the matched alias is not rendered here.
        crate::domain::models::ItemPrincipal::A2aBound(pin) => pin.as_str().to_owned(),
        crate::domain::models::ItemPrincipal::Unknown => "unknown-peer".to_owned(),
    }
}

/// Copy for a transport-admission row.
///
/// States what the operator did and, for a revocation, the one true observable.
/// ⛔ Never that a connection closed, a session ended, a key rotated, or that
/// anything already delivered was recalled.
fn transport_admission_summary(alias: &str, outcome: PeerAdmissionOutcome) -> String {
    let alias = if alias.trim().is_empty() {
        "—"
    } else {
        alias
    };
    match outcome {
        PeerAdmissionOutcome::Pinned => {
            format!("operator pinned transport admission for '{alias}'")
        }
        PeerAdmissionOutcome::Revoked => format!(
            "operator revoked transport admission for '{alias}'; the next frame is refused; \
             open connections stay open and already-delivered bytes stay delivered"
        ),
        PeerAdmissionOutcome::ImportRefused => {
            format!("operator import refused for '{alias}'; the pinned key stands")
        }
        PeerAdmissionOutcome::Unknown => {
            format!("transport admission outcome for '{alias}' is unknown; no admission claim")
        }
    }
}

/// Copy for a divergent-head row (Story 18.4a, FR150-a).
///
/// ⛔ States the observation and stops. It does **not** say the peer lied, that
/// it was excluded, that either head is the true one, or that anything was
/// enforced — this host compared two claims and they disagree, and that is the
/// entire content of the record.
fn peer_equivocation_summary(issuer: Option<&PeerId>, sequence: u64) -> String {
    match issuer {
        Some(issuer) => format!(
            "two different heads seen for {}'s topic feed at sequence {sequence}; \
             both are recorded, nothing was excluded",
            issuer.as_str()
        ),
        None => format!(
            "two different heads seen for a topic feed at sequence {sequence}; \
             the feed owner was not named, and nothing was excluded"
        ),
    }
}

fn peer_topic_received_summary(artifacts: &[String], sequence: u64) -> String {
    match artifacts {
        [] => format!(
            "topic handles received at feed sequence {sequence}; no artifact ids were recorded"
        ),
        [id] => format!(
            "topic handle received for artifact {id} at feed sequence {sequence}; \
             the artifact itself stays on the sender"
        ),
        ids => format!(
            "{} topic handles received at feed sequence {sequence}: {}; \
             the artifacts themselves stay on the sender",
            ids.len(),
            ids.join(", ")
        ),
    }
}

/// Copy for an outbound frame-attempt row.
///
/// ⛔ Says only what the verdict said. A written frame with no answer reports an
/// unknown outcome; it is never rounded up, and the word *accepted* appears only
/// when the peer actually said so.
fn peer_frame_summary(
    outcome: PeerFrameAttemptOutcome,
    refusal: Option<FrameRefusal>,
    bytes: usize,
) -> String {
    match outcome {
        PeerFrameAttemptOutcome::Accepted => {
            format!("peer accepted this host's frame ({bytes} bytes)")
        }
        PeerFrameAttemptOutcome::Refused => format!(
            "peer refused this host's frame ({bytes} bytes): {}",
            frame_refusal_label(refusal.unwrap_or_default())
        ),
        PeerFrameAttemptOutcome::SendFailed => {
            format!("this host could not send a frame ({bytes} bytes); nothing reached the peer")
        }
        PeerFrameAttemptOutcome::OutcomeUnknown => format!(
            "this host sent a frame ({bytes} bytes); the peer did not answer, so the outcome is \
             unknown"
        ),
        PeerFrameAttemptOutcome::Unknown => {
            format!("outbound frame outcome ({bytes} bytes) is unknown; no claim either way")
        }
    }
}

/// The wire-stable label for one refusal class.
///
/// One label table, shared by the journal row and the `peer ping` line, so the
/// two faces of one verdict cannot drift.
#[must_use]
pub fn frame_refusal_label(refusal: FrameRefusal) -> &'static str {
    match refusal {
        FrameRefusal::NotAdmitted => "this host is not in the peer's allowlist",
        FrameRefusal::SignatureInvalid => "the peer did not accept the frame's signature",
        FrameRefusal::FeedPositionMismatch => "the frame's position in this host's feed",
        FrameRefusal::Expired => "the frame's validity window had closed",
        FrameRefusal::Malformed => "the peer could not read the frame",
        FrameRefusal::Declined => "the recipient declined it",
        FrameRefusal::Unavailable => "the peer could not take it",
        _ => "a reason this build does not recognise",
    }
}

/// Fold an ordered journal into the transparency rows every surface renders.
///
/// *Projection-fold* decision core: effect-free, sync, no I/O. The adapter
/// streams entries in; this function never opens a file.
#[must_use]
pub fn fold_transparency<'a>(
    entries: impl IntoIterator<Item = &'a JournalEntry>,
) -> Vec<TransparencyRow> {
    let mut rows: Vec<TransparencyRow> = Vec::new();
    let mut positions = std::collections::HashMap::<u64, usize>::new();
    for entry in entries {
        if let JournalRecord::Room(RoomEvent::AutoResponseRetracted {
            target_seq,
            retracted_at_ms,
        }) = &entry.record
        {
            if let Some(index) = positions.get(target_seq).copied()
                && rows[index].retracted_at_ms.is_none()
            {
                rows[index].retracted_at_ms = if *retracted_at_ms == 0 {
                    entry.has_timestamp().then_some(entry.recorded_at_ms)
                } else {
                    Some(*retracted_at_ms)
                };
            }
            continue;
        }
        if let Some(row) = transparency_row(entry) {
            // AC5 retractions name PeerDisclosure rows. Never turn an
            // admission, refusal, or other projection into a retraction target.
            if row.kind == TransparencyKind::Disclosed {
                positions.insert(row.seq, rows.len());
            }
            rows.push(row);
        }
    }
    rows
}
/// Row filter shared by every transparency renderer.
///
/// Grammar: `direction=inbound|outbound|unknown`,
/// `kind=<label>` for any value [`TransparencyKind::label`] renders — every
/// rendered kind is nameable, which is what Story 19.16b closed
/// (`DF-19-16C-UNFILTERABLE-TRANSPARENCY-KINDS`); the parser's own refusal
/// lists the set,
/// `peer=<substring>`, or a bare substring matched against the whole row.
/// `direction` and `kind` may appear once; repeated peer and bare-text terms
/// are ANDed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransparencyFilter {
    terms: Vec<TransparencyFilterTerm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TransparencyFilterTerm {
    Direction(Direction),
    Kind(TransparencyKind),
    Peer(String),
    Text(String),
}

impl TransparencyFilter {
    /// Parse a non-empty transparency filter.
    ///
    /// # Errors
    ///
    /// Returns an operator-facing error for an empty, malformed, or unknown
    /// term. Refusing an invalid filter is safer than silently returning every
    /// row.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut terms = Vec::new();
        let mut saw_direction = false;
        let mut saw_kind = false;
        for term in spec.split_whitespace() {
            let Some((key, value)) = term.split_once('=') else {
                terms.push(TransparencyFilterTerm::Text(term.to_ascii_lowercase()));
                continue;
            };
            match key {
                "direction" => {
                    if saw_direction {
                        return Err("direction filter may appear only once".to_owned());
                    }
                    saw_direction = true;
                    terms.push(TransparencyFilterTerm::Direction(match value {
                        "inbound" => Direction::Inbound,
                        "outbound" => Direction::Outbound,
                        "unknown" => Direction::Unknown,
                        _ => {
                            return Err(format!(
                                "unknown direction `{value}` — valid: inbound, outbound, unknown"
                            ));
                        }
                    }));
                }
                "kind" => {
                    if saw_kind {
                        return Err("kind filter may appear only once".to_owned());
                    }
                    saw_kind = true;
                    terms.push(TransparencyFilterTerm::Kind(match value {
                        "accepted" => TransparencyKind::Accepted,
                        "refused" => TransparencyKind::Rejected,
                        "dispatched" => TransparencyKind::Dispatched,
                        "awaiting-approval" => TransparencyKind::AwaitingApproval,
                        "status-query" => TransparencyKind::StatusQueried,
                        "disclosed" => TransparencyKind::Disclosed,
                        "room-role-granted" => TransparencyKind::RoomRoleGranted,
                        "room-role-revoked" => TransparencyKind::RoomRoleRevoked,
                        "transport-admission" => TransparencyKind::TransportAdmission,
                        "peer-frame" => TransparencyKind::PeerFrameAttempted,
                        "peer-equivocated" => TransparencyKind::PeerEquivocated,
                        "topic-received" => TransparencyKind::PeerTopicReceived,
                        "item-received" => TransparencyKind::RecipientItemReceived,
                        "item-acknowledged" => TransparencyKind::RecipientItemAcknowledged,
                        "item-removed" => TransparencyKind::RecipientItemRemoved,
                        "item-retracted" => TransparencyKind::RecipientItemRetracted,
                        "item-replied" => TransparencyKind::RecipientItemReplied,
                        "reply-observed" => TransparencyKind::PeerReplyObserved,
                        // `DF-19-16C-UNFILTERABLE-TRANSPARENCY-KINDS`, paid by
                        // Story 19.16b: these four RENDER but could not be
                        // named in `kind=`. ⛔ Not "fixed" by tabulating
                        // `glyph()`/`label()` — a runtime table cannot be
                        // compile-forced, and 19.16c removed both wildcards
                        // there precisely so an omission is a compile error.
                        "consent-granted" => TransparencyKind::ConsentGranted,
                        "consent-revoked" => TransparencyKind::ConsentRevoked,
                        "surfaced" => TransparencyKind::InteractionSurfaced,
                        "digest-flushed" => TransparencyKind::DigestFlushed,
                        "unknown" => TransparencyKind::Unknown,
                        _ => {
                            return Err(format!(
                                "unknown kind `{value}` — valid: accepted, refused, dispatched, \
                                 awaiting-approval, status-query, disclosed, consent-granted, \
                                 consent-revoked, room-role-granted, room-role-revoked, \
                                 transport-admission, peer-frame, peer-equivocated, topic-received, \
                                 item-received, item-acknowledged, item-removed, \
                                 item-retracted, item-replied, reply-observed, surfaced, \
                                 digest-flushed, unknown"
                            ));
                        }
                    }));
                }
                "peer" if !value.is_empty() => {
                    terms.push(TransparencyFilterTerm::Peer(value.to_ascii_lowercase()));
                }
                "peer" => return Err("peer filter must not be empty".to_owned()),
                _ => {
                    return Err(format!(
                        "unknown filter key `{key}` — valid: direction, kind, peer, or a bare \
                         substring"
                    ));
                }
            }
        }
        if terms.is_empty() {
            return Err("filter must contain at least one term".to_owned());
        }
        Ok(Self { terms })
    }

    #[must_use]
    pub fn matches(&self, row: &TransparencyRow) -> bool {
        self.terms.iter().all(|term| match term {
            TransparencyFilterTerm::Direction(want) => *want == row.direction,
            TransparencyFilterTerm::Kind(want) => *want == row.kind,
            TransparencyFilterTerm::Peer(want) => row.peer.to_ascii_lowercase().contains(want),
            TransparencyFilterTerm::Text(want) => {
                row.one_line().to_ascii_lowercase().contains(want)
            }
        })
    }
}

/// Render the rows as the `transparency.jsonl` export body.
///
/// One JSON object per line, `seq`-ordered. Regenerated whole on every export
/// — never appended — which is what makes a re-export byte-identical to the
/// previous good one for an unchanged journal.
#[must_use]
pub fn render_export(rows: &[TransparencyRow]) -> String {
    let mut out = String::new();
    for row in rows {
        let mut value = serde_json::json!({
            "seq": row.seq,
            "recordedAtMs": row.recorded_at_ms,
            "direction": row.direction.label(),
            "kind": row.kind.label(),
            "peer": row.peer,
            "task": row.task,
            "summary": row.summary,
            "responseProvenance": row.provenance.as_ref().map(
                crate::domain::models::InteractionPolicySnapshot::response_clause
            ),
            "notificationProvenance": row.provenance.as_ref().map(
                crate::domain::models::InteractionPolicySnapshot::notification_clause
            ),
            "structural_replay": STRUCTURAL_REPLAY_CLAIM,
        });
        if let Some(rail) = row.rail {
            value["rail"] = serde_json::Value::from(rail.as_str());
        }
        // Story 19.16d `AC5(d)` (owner: EXPAND) — the retract mark reaches the
        // export, read from the one field every face reads. ⛔ Additive and
        // optional, the `acknowledgedBeforeRemoval` discipline: emitted only
        // when present, never `null` on every unmarked row — which would
        // rewrite every existing line and break the byte-identical re-export
        // this function's doc promises for an unchanged journal.
        if let Some(retracted_at_ms) = row.retracted_at_ms {
            value["retractedAtMs"] = serde_json::Value::from(retracted_at_ms);
        }
        // Owner answer 2: the loopback collapse is durable on the recipient's
        // ledger, not only in a response body. Same additive discipline.
        if row.principal_collapsed {
            value["principalCollapsed"] = serde_json::Value::Bool(true);
        }
        out.push_str(&value.to_string());
        out.push('\n');
    }
    out
}

/// One point-in-time projection of the transparency journal.
#[derive(Clone, Debug, Default)]
pub struct TransparencyReport {
    /// Rows in journal order.
    pub rows: Vec<TransparencyRow>,
    /// Structural divergences in the source journal.
    pub findings: Vec<StructuralDivergence>,
}

impl TransparencyReport {
    /// `true` only when the source journal is structurally replayable.
    #[must_use]
    pub fn is_structurally_consistent(&self) -> bool {
        self.findings.is_empty()
    }

    /// Operator-facing structural-divergence summary, if any.
    #[must_use]
    pub fn structural_divergence_report(&self) -> Option<String> {
        (!self.findings.is_empty()).then(|| {
            let detail = self
                .findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "source journal has structural divergences; output is not structurally \
                 replayable: {detail}"
            )
        })
    }
}

/// What structural replay validation found in the source journal (AC7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StructuralDivergence {
    /// The journal's schema version is not one this build can structurally
    /// replay.
    UnsupportedSchema { seq: u64, found: u32 },
    /// `seq` is not contiguous from 1.
    SequenceGap { expected: u64, found: u64 },
    /// A persisted nonlegacy timestamp descends while `seq` advances.
    TimestampDescent {
        seq: u64,
        recorded_at_ms: i64,
        previous_seq: u64,
        previous_recorded_at_ms: i64,
    },
}

impl std::fmt::Display for StructuralDivergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema { seq, found } => write!(
                f,
                "entry {seq} declares schema version {found}, this build reads {}",
                node_journal::NODE_JOURNAL_SCHEMA_VERSION
            ),
            Self::SequenceGap { expected, found } => {
                write!(
                    f,
                    "sequence discontinuity: expected {expected}, found {found}"
                )
            }
            Self::TimestampDescent {
                seq,
                recorded_at_ms,
                previous_seq,
                previous_recorded_at_ms,
            } => write!(
                f,
                "persisted timestamp descends: seq {previous_seq}@{previous_recorded_at_ms}ms \
                 precedes seq {seq}@{recorded_at_ms}ms"
            ),
        }
    }
}

/// Renderer-facing result of replacing `transparency.jsonl`.
#[derive(Clone, Debug)]
pub struct TransparencyExport {
    pub path: PathBuf,
    /// Actual unfiltered row count in the snapshot written to disk.
    pub rows: usize,
    pub findings: Vec<StructuralDivergence>,
}

/// Validate only the durable stream's replay structure (AC7).
///
/// This detects unsupported schema versions, sequence discontinuities, and a
/// descent in persisted nonlegacy timestamps. It does not establish payload
/// preservation, protect against suffix deletion or rollback, validate
/// recomputed metadata, or authenticate content provenance.
///
/// An atomic `JournalRecord::Batch` line is flattened into N entries that share
/// one `seq`, so repeats of the immediately preceding `seq` are legal. Equal
/// timestamps and legacy timestamp zero are legal; only a descending
/// nonlegacy timestamp is a structural divergence.
#[must_use]
pub fn validate_replay_structure(entries: &[JournalEntry]) -> Vec<StructuralDivergence> {
    let mut findings = Vec::new();
    let mut expected_seq = 1u64;
    let mut previous_nonlegacy_timestamp: Option<(u64, i64)> = None;
    for entry in entries {
        if entry.schema_version != node_journal::NODE_JOURNAL_SCHEMA_VERSION {
            findings.push(StructuralDivergence::UnsupportedSchema {
                seq: entry.seq,
                found: entry.schema_version,
            });
        }
        // `expected_seq - 1` is the previous line's `seq`: a flattened batch
        // repeats it legitimately.
        let repeats_batch_line = expected_seq > 1 && entry.seq == expected_seq - 1;
        if entry.seq != expected_seq && !repeats_batch_line {
            findings.push(StructuralDivergence::SequenceGap {
                expected: expected_seq,
                found: entry.seq,
            });
        }
        expected_seq = entry.seq.saturating_add(1);
        if entry.has_timestamp()
            && let Some((previous_seq, previous_recorded_at_ms)) = previous_nonlegacy_timestamp
            && entry.recorded_at_ms < previous_recorded_at_ms
        {
            findings.push(StructuralDivergence::TimestampDescent {
                seq: entry.seq,
                recorded_at_ms: entry.recorded_at_ms,
                previous_seq,
                previous_recorded_at_ms,
            });
        }
        if entry.has_timestamp() {
            previous_nonlegacy_timestamp = Some((entry.seq, entry.recorded_at_ms));
        }
    }
    findings
}

/// `a2a-inbound-approval:{task}` / `a2a-status-query:{task}` gate strings are
/// the shipped stringly-encoded vocabulary for host-local A2A admission
/// records. Anything else is not a transparency record.
fn classify_a2a_gate(gate: &str) -> Option<(TransparencyKind, String)> {
    if let Some(task) = gate.strip_prefix("a2a-inbound-approval:") {
        return Some((TransparencyKind::AwaitingApproval, task.to_owned()));
    }
    if let Some(task) = gate.strip_prefix("a2a-status-query:") {
        return Some((TransparencyKind::StatusQueried, task.to_owned()));
    }
    None
}

/// Recover a plain legacy A2A task suffix from a node id.
///
/// Production node ids encode remote identifiers as `p-<base64url>/t-<base64url>`.
/// That representation is internal routing metadata, not an original remote
/// task id, so it is never disclosed as one. New events carry their original
/// task id explicitly; only pre-18.2 plain suffixes are recovered here.
fn legacy_task_id_from_node(node: &str) -> Option<String> {
    let rest = node
        .strip_prefix("a2a-in/")
        .or_else(|| node.strip_prefix("a2a/"))?;
    let (peer, task) = rest.split_once('/')?;
    if peer.starts_with("p-") && task.starts_with("t-") {
        return None;
    }
    (!task.is_empty() && !task.contains('/')).then(|| task.to_owned())
}

/// Fixed, host-authored summaries. `Policy { detail }` is the one arm carrying
/// free text; every caller of this function sanitizes the result.
fn reject_reason_summary(reason: &RejectReason) -> String {
    match reason {
        RejectReason::Policy { detail } => detail.clone(),
        RejectReason::InvalidSignature => "refused: invalid signature".to_owned(),
        RejectReason::Expired => "refused: envelope expired".to_owned(),
        RejectReason::Replay => "refused: replayed envelope".to_owned(),
        RejectReason::UnknownRecipient => "refused: unknown recipient".to_owned(),
        RejectReason::Malformed => "refused: malformed envelope".to_owned(),
    }
}

/// `YYYY-MM-DD HH:MM:SS` in UTC from unix milliseconds, without pulling a date
/// crate into `domain/` (which may depend only on serde/thiserror/async-trait/
/// tracing).
#[must_use]
pub fn format_unix_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Howard Hinnant's `civil_from_days` — days since 1970-01-01 to (y, m, d).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{AgentId, ContentHash, PeerId};

    #[test]
    fn cross_rail_projection_keeps_legacy_bytes_and_labels_new_rows() {
        let legacy = serde_json::json!({
            "event": "remote_envelope_accepted", "peer": peer().as_str(),
            "node": "a2a-in/peer/task", "content_hash": "00".repeat(32),
            "direction": "inbound", "task": "same-task"
        });
        let event: RoomEvent = serde_json::from_value(legacy.clone()).unwrap();
        let old = transparency_row(&room_entry(1, 1, event)).unwrap();
        let old_line = old.one_line();
        let old_export = render_export(std::slice::from_ref(&old));
        assert!(!old_line.contains("via "));
        assert!(!old_export.contains("\"rail\""));
        // Pinned literal bytes: the rail-less legacy row is the pre-19.18f
        // rendering, not merely self-consistent with today's code.
        assert_eq!(
            old_line,
            format!(
                "← inbound ✓ accepted · peer {} · task same-task · task accepted and executing",
                peer().as_str()
            )
        );
        assert_eq!(
            old_export,
            format!(
                "{{\"direction\":\"inbound\",\"kind\":\"accepted\",\"notificationProvenance\":null,\
                 \"peer\":\"{}\",\"recordedAtMs\":1,\"responseProvenance\":null,\"seq\":1,\
                 \"structural_replay\":\"{STRUCTURAL_REPLAY_CLAIM}\",\
                 \"summary\":\"task accepted and executing\",\"task\":\"same-task\"}}\n",
                peer().as_str()
            )
        );
        let mut rap = legacy.clone();
        rap["rail"] = serde_json::json!("rap");
        let rap_row =
            transparency_row(&room_entry(1, 1, serde_json::from_value(rap).unwrap())).unwrap();
        assert_eq!(
            rap_row.one_line(),
            format!(
                "← inbound ✓ accepted via RAP · peer {} · task same-task · {RAP_ACCEPTED_SUMMARY}",
                peer().as_str()
            )
        );
        assert_eq!(
            render_export(std::slice::from_ref(&rap_row)),
            format!(
                "{{\"direction\":\"inbound\",\"kind\":\"accepted\",\"notificationProvenance\":null,\
                 \"peer\":\"{}\",\"rail\":\"rap\",\"recordedAtMs\":1,\"responseProvenance\":null,\
                 \"seq\":1,\"structural_replay\":\"{STRUCTURAL_REPLAY_CLAIM}\",\
                 \"summary\":\"{RAP_ACCEPTED_SUMMARY}\",\"task\":\"same-task\"}}\n",
                peer().as_str()
            )
        );
        assert!(!TransparencyFilter::parse("via").unwrap().matches(&old));
        for (rail, label, summary) in [
            (
                "rap",
                "RAP",
                "message delivered one way; no task runs and nothing is sent back",
            ),
            ("a2a", "A2A", "task accepted and executing"),
            ("future", "unknown rail", "task accepted and executing"),
        ] {
            let mut value = legacy.clone();
            value["rail"] = serde_json::json!(rail);
            let event: RoomEvent = serde_json::from_value(value).unwrap();
            let row = transparency_row(&room_entry(1, 1, event)).unwrap();
            assert!(
                row.one_line().contains(&format!("accepted via {label}")),
                "{}",
                row.one_line()
            );
            assert_eq!(row.summary, summary);
            assert!(
                TransparencyFilter::parse(&format!("via {label}"))
                    .unwrap()
                    .matches(&row)
            );
            let export: serde_json::Value =
                serde_json::from_str(render_export(&[row]).trim()).unwrap();
            assert_eq!(
                export["rail"],
                if rail == "future" { "unknown" } else { rail }
            );
        }
        let event: RoomEvent = serde_json::from_value(legacy).unwrap();
        let replay = transparency_row(&room_entry(1, 1, event)).unwrap();
        assert_eq!(replay.one_line(), old_line);
        assert_eq!(render_export(&[replay]), old_export);
    }

    /// Story 19.18f: the rail reaches a row only from accept/refuse events.
    /// A refusal's summary is the reason, whatever the rail; every other kind
    /// (item-received, dispatched, disclosed, unknown) carries no rail and
    /// renders/exports exactly as before.
    #[test]
    fn rail_reaches_only_accept_and_refuse_rows_and_never_changes_refusal_summary() {
        use crate::domain::models::{
            Authorship, ItemAddress, ItemId, SemanticMessageType, SendAuthorization,
        };

        let refusal = |rail: Option<PeerRail>| {
            transparency_row(&room_entry(
                2,
                1_700_000_000_001,
                RoomEvent::RemoteEnvelopeRejected {
                    rail,
                    peer: peer(),
                    reason: RejectReason::Policy {
                        detail: "policy".to_owned(),
                    },
                    direction: Direction::Outbound,
                    task: Some("outbound-task".to_owned()),
                },
            ))
            .expect("refusal projects")
        };
        let legacy = refusal(None);
        assert_eq!(legacy.rail, None);
        assert_eq!(
            legacy.one_line(),
            format!(
                "→ outbound ✗ refused · peer {} · task outbound-task · policy",
                peer().as_str()
            )
        );
        assert_eq!(
            render_export(std::slice::from_ref(&legacy)),
            format!(
                "{{\"direction\":\"outbound\",\"kind\":\"refused\",\"notificationProvenance\":null,\
                 \"peer\":\"{}\",\"recordedAtMs\":1700000000001,\"responseProvenance\":null,\
                 \"seq\":2,\"structural_replay\":\"{STRUCTURAL_REPLAY_CLAIM}\",\
                 \"summary\":\"policy\",\"task\":\"outbound-task\"}}\n",
                peer().as_str()
            )
        );
        for rail in [PeerRail::Rap, PeerRail::A2a, PeerRail::Unknown] {
            let row = refusal(Some(rail));
            assert_eq!(row.rail, Some(rail));
            assert_eq!(row.kind, TransparencyKind::Rejected);
            assert_eq!(
                row.summary, "policy",
                "refusal summary ignores rail {rail:?}"
            );
            assert_eq!(
                row.one_line(),
                format!(
                    "→ outbound ✗ refused via {} · peer {} · task outbound-task · policy",
                    rail.label(),
                    peer().as_str()
                )
            );
            let export: serde_json::Value =
                serde_json::from_str(render_export(std::slice::from_ref(&row)).trim()).unwrap();
            assert_eq!(export["rail"], rail.as_str());
            assert_eq!(export["summary"], "policy");
            let mut without_rail = export.clone();
            without_rail.as_object_mut().unwrap().remove("rail");
            let legacy_export: serde_json::Value =
                serde_json::from_str(render_export(std::slice::from_ref(&legacy)).trim()).unwrap();
            assert_eq!(
                without_rail, legacy_export,
                "rail is the only added export key"
            );
            assert!(
                TransparencyFilter::parse("kind=refused")
                    .unwrap()
                    .matches(&row)
            );
        }

        let address = ItemAddress::from_a2a_ingress(peer(), ItemId::from_replay("ri_question"));
        let non_rail_events = [
            RoomEvent::RecipientItemReceived {
                stories: None,
                selected_for: None,
                address,
                task: "sender-task".to_owned(),
                alias: None,
                message_type: SemanticMessageType::Unknown,
                authorship: Authorship::Unknown,
                send_authorization: SendAuthorization::Unknown,
                content: "private body must not enter the ledger".to_owned(),
                in_reply_to: None,
                capability_hash: None,
                reply_capability_matched: false,
            },
            RoomEvent::RemoteEnvelopeDispatched {
                peer: peer(),
                task: Some("sender-message-1".to_owned()),
                bytes: 3,
                act: crate::domain::models::DispatchAct::Task,
                content_hash: None,
                endpoint: None,
                action: None,
                authorship: Authorship::Unknown,
                send_authorization: SendAuthorization::Unknown,
            },
            RoomEvent::PeerDisclosure {
                peer: Some(peer()),
                node: AgentId::root(),
                task: None,
                disclosed_bytes: 4,
                authorship: Authorship::Unknown,
                send_authorization: SendAuthorization::Unknown,
            },
            RoomEvent::Unrecognized,
        ];
        let expected_kinds = [
            TransparencyKind::RecipientItemReceived,
            TransparencyKind::Dispatched,
            TransparencyKind::Disclosed,
            TransparencyKind::Unknown,
        ];
        for (event, kind) in non_rail_events.into_iter().zip(expected_kinds) {
            let row = transparency_row(&room_entry(3, 3, event)).expect("row projects");
            assert_eq!(row.kind, kind);
            assert_eq!(row.rail, None, "{kind:?} rows never carry a rail");
            assert!(!row.one_line().contains(" via "), "{}", row.one_line());
            assert!(
                !render_export(std::slice::from_ref(&row)).contains("\"rail\""),
                "{kind:?} export carries no rail key"
            );
        }
    }

    fn peer() -> PeerId {
        PeerId::from_public_key(&[7u8; 32]).unwrap()
    }

    fn room_entry(seq: u64, recorded_at_ms: i64, event: RoomEvent) -> JournalEntry {
        JournalEntry::new(seq, JournalRecord::Room(event), recorded_at_ms)
    }

    #[test]
    fn topic_received_rows_render_all_summary_forms_and_defaults() {
        let id = "ab".repeat(32);
        let second = "cd".repeat(32);
        for (artifacts, expected) in [
            (
                vec![id.clone()],
                format!(
                    "topic handle received for artifact {id} at feed sequence 7; the artifact itself stays on the sender"
                ),
            ),
            (
                vec![id.clone(), second.clone()],
                format!(
                    "2 topic handles received at feed sequence 7: {id}, {second}; the artifacts themselves stay on the sender"
                ),
            ),
            (
                vec![],
                "topic handles received at feed sequence 7; no artifact ids were recorded"
                    .to_owned(),
            ),
        ] {
            let row = transparency_row(&room_entry(
                1,
                1,
                RoomEvent::PeerTopicHandlesReceived {
                    peer: Some(peer()),
                    topic: "arch-review".to_owned(),
                    sequence: 7,
                    artifacts,
                },
            ))
            .expect("receipt renders");
            assert_eq!(row.summary, expected);
            assert_eq!(row.kind, TransparencyKind::PeerTopicReceived);
            assert_eq!(row.kind.glyph(), "⇣");
            assert_eq!(row.kind.label(), "topic-received");
            assert_eq!(row.direction, Direction::Inbound);
            assert_eq!(row.peer, peer().as_str());
            assert_eq!(row.task.as_deref(), Some("arch-review"));
            assert!(
                TransparencyFilter::parse("kind=topic-received")
                    .unwrap()
                    .matches(&row)
            );
            assert!(
                !TransparencyFilter::parse("kind=peer-equivocated")
                    .unwrap()
                    .matches(&row)
            );
            for banned in [
                "authenticated",
                "tamper",
                "signed",
                "audit",
                "evidence",
                "proof",
                "verified",
                "replicat",
                "cannot read",
                "ciphertext",
                "event bus decision",
            ] {
                assert!(
                    !row.one_line().to_ascii_lowercase().contains(banned),
                    "{banned}"
                );
            }
        }
        let event = serde_json::from_str(r#"{"event":"peer_topic_handles_received"}"#).unwrap();
        let row = transparency_row(&room_entry(1, 1, event)).expect("legacy defaults render");
        assert_eq!(row.peer, "—");
        assert_eq!(row.task.as_deref(), Some(""));
        assert_eq!(
            row.summary,
            "topic handles received at feed sequence 0; no artifact ids were recorded"
        );
        assert!(
            TransparencyFilter::parse("kind=not-a-kind")
                .unwrap_err()
                .contains("topic-received")
        );
        let event = RoomEvent::PeerTopicHandlesReceived {
            peer: None,
            topic: String::new(),
            sequence: 1,
            artifacts: vec![id; 12],
        };
        let row = transparency_row(&room_entry(1, 1, event)).unwrap();
        assert!(row.summary.ends_with(TRUNCATION_MARKER));
        assert_eq!(
            row.summary.len(),
            MAX_SUMMARY_BYTES + TRUNCATION_MARKER.len()
        );
    }

    #[test]
    fn topic_received_glyph_differs_from_every_other_kind() {
        use TransparencyKind::*;
        for other in [
            Accepted,
            Rejected,
            Dispatched,
            AwaitingApproval,
            StatusQueried,
            Disclosed,
            ConsentGranted,
            ConsentRevoked,
            RoomRoleGranted,
            RoomRoleRevoked,
            TransportAdmission,
            PeerFrameAttempted,
            PeerEquivocated,
            RecipientItemReceived,
            RecipientItemAcknowledged,
            RecipientItemRemoved,
            RecipientItemRetracted,
            RecipientItemReplied,
            PeerReplyObserved,
            InteractionSurfaced,
            DigestFlushed,
            Unknown,
        ] {
            assert_ne!(
                PeerTopicReceived.glyph(),
                other.glyph(),
                "{}",
                other.label()
            );
        }
    }

    #[test]
    fn story19_20_recipient_log_alias_and_provenance_matrix() {
        use crate::domain::models::{
            Authorship, ItemAddress, ItemId, SemanticMessageType, SendAuthorization,
        };

        let address = ItemAddress::from_a2a_ingress(peer(), ItemId::from_replay("ri_question"));
        for (authorship, send_authorization, tags) in [
            (
                Authorship::HumanWritten,
                SendAuthorization::HumanDecided,
                "",
            ),
            (
                Authorship::AgentComposed,
                SendAuthorization::HumanDecided,
                " [agent-composed]",
            ),
            (
                Authorship::AgentComposed,
                SendAuthorization::Automatic,
                " [agent-composed] [auto-sent]",
            ),
            (Authorship::Unknown, SendAuthorization::Unknown, ""),
        ] {
            for (alias, attribution) in [
                (None, ""),
                (Some("Tom"), " from Tom"),
                (Some("T\x1bo\rm\u{9b}\n"), " from Tom"),
            ] {
                let received = RoomEvent::RecipientItemReceived {
                    stories: None,
                    selected_for: None,
                    address: address.clone(),
                    task: "sender-task".to_owned(),
                    alias: alias.map(str::to_owned),
                    message_type: SemanticMessageType::Unknown,
                    authorship,
                    send_authorization,
                    content: "private body must not enter the ledger".to_owned(),
                    in_reply_to: None,
                    capability_hash: None,
                    reply_capability_matched: false,
                };
                let row = transparency_row(&room_entry(1, 1, received)).unwrap();
                assert_eq!(
                    row.summary,
                    format!("recipient item received{attribution}{tags}")
                );
                assert_eq!(row.peer, item_principal_label(address.principal()));
                assert_eq!(row.direction, Direction::Inbound);
                assert_eq!(row.task.as_deref(), Some("ri_question"));

                let acknowledged = RoomEvent::RecipientItemAcknowledged {
                    address: address.clone(),
                    alias: alias.map(str::to_owned),
                };
                let row = transparency_row(&room_entry(2, 2, acknowledged)).unwrap();
                assert_eq!(
                    row.summary,
                    format!("recipient item{attribution} acknowledged")
                );
                assert_eq!(row.peer, item_principal_label(address.principal()));
                assert_eq!(row.direction, Direction::Unknown);
            }
        }
    }

    #[test]
    fn strips_c0_and_c1_but_keeps_legitimate_unicode() {
        let hostile = "task\x1b[2K\rid\u{9b}31m";
        assert_eq!(sanitize_disclosable(hostile, 64), "task[2Kid31m");

        // Positive control: RTL marks, combining marks, CJK and emoji all
        // survive byte-for-byte. A strip that mangles legitimate text is a
        // different bug wearing the same fix.
        let legitimate = "مرحبا e\u{301}\u{200f} 日本語 🚀";
        assert_eq!(sanitize_disclosable(legitimate, 256), legitimate);
    }

    #[test]
    fn truncation_is_visible_never_silent() {
        let long = "a".repeat(600);
        let out = sanitize_disclosable(&long, 16);
        assert_eq!(out, format!("{}{TRUNCATION_MARKER}", "a".repeat(16)));
        assert!(out.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn truncation_never_splits_a_codepoint() {
        // 3-byte chars against a 5-byte budget: one fits whole, the second
        // must be dropped rather than halved (a split codepoint would make the
        // export invalid UTF-8).
        assert_eq!(
            sanitize_disclosable("日本語", 5),
            format!("日{TRUNCATION_MARKER}")
        );
        assert_eq!(
            sanitize_disclosable("日本語", 6),
            format!("日本{TRUNCATION_MARKER}")
        );
        assert_eq!(sanitize_disclosable("日本語", 9), "日本語");
    }

    #[test]
    fn pre_18_2_entry_renders_unknown_time_never_epoch_zero() {
        let entry = room_entry(
            1,
            0,
            RoomEvent::RemoteEnvelopeRejected {
                rail: None,
                peer: peer(),
                reason: RejectReason::Policy {
                    detail: "nope".to_owned(),
                },
                direction: Direction::Unknown,
                task: None,
            },
        );
        let row = transparency_row(&entry).expect("rejection projects");
        assert_eq!(row.recorded_at_ms, None);
        assert_eq!(row.timestamp_label(), "—");
        assert_eq!(row.direction, Direction::Unknown);
        assert_eq!(row.direction.label(), "unknown");
    }

    #[test]
    fn unrecognised_variant_renders_a_row_never_a_drop() {
        let entry = room_entry(1, 5, RoomEvent::Unrecognized);
        let row = transparency_row(&entry).expect("unknown records still render");
        assert_eq!(row.kind, TransparencyKind::Unknown);
        assert!(row.summary.contains("unrecognised"));
    }

    #[test]
    fn dispatched_event_projects_filters_exports_and_names_its_valid_kind() {
        let entry = room_entry(
            7,
            1_700_000_000_123,
            RoomEvent::RemoteEnvelopeDispatched {
                peer: peer(),
                task: Some("sender-message-1".to_owned()),
                bytes: "Καλημέρα 🌕".len(),
                act: crate::domain::models::DispatchAct::Task,
                content_hash: None,
                endpoint: None,
                action: None,
                authorship: crate::domain::models::Authorship::Unknown,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
            },
        );
        let row = transparency_row(&entry).expect("dispatch projects");

        assert_eq!(row.kind, TransparencyKind::Dispatched);
        assert_eq!(row.kind.glyph(), "↑");
        assert_eq!(row.kind.label(), "dispatched");
        assert_eq!(row.direction, Direction::Outbound);
        assert_eq!(row.task.as_deref(), Some("sender-message-1"));
        assert_eq!(row.recorded_at_ms, Some(1_700_000_000_123));
        assert!(row.summary.contains("21 bytes"), "{}", row.summary);
        assert!(!row.summary.contains("Καλημέρα"));
        assert!(
            TransparencyFilter::parse("kind=dispatched")
                .expect("dispatched filter parses")
                .matches(&row)
        );
        assert!(render_export(std::slice::from_ref(&row)).contains(r#""kind":"dispatched""#));

        let error = TransparencyFilter::parse("kind=not-a-kind").unwrap_err();
        assert!(error.contains("dispatched"), "{error}");
    }

    #[test]
    fn duplicate_retractions_mark_disclosure_once_and_add_no_rows() {
        let entries = [
            room_entry(
                1,
                1_700_000_000_000,
                RoomEvent::PeerDisclosure {
                    peer: Some(peer()),
                    node: AgentId::from_validated("peer-response-node"),
                    task: Some("remote-task".to_owned()),
                    disclosed_bytes: 42,
                    authorship: crate::domain::models::Authorship::Unknown,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                },
            ),
            room_entry(
                2,
                1_700_000_060_000,
                RoomEvent::AutoResponseRetracted {
                    target_seq: 1,
                    retracted_at_ms: 1_700_000_060_000,
                },
            ),
            room_entry(
                3,
                1_700_000_120_000,
                RoomEvent::AutoResponseRetracted {
                    target_seq: 1,
                    retracted_at_ms: 1_700_000_060_000,
                },
            ),
        ];

        let rows = fold_transparency(&entries);
        assert_eq!(
            rows.len(),
            1,
            "retraction appends must not duplicate or delete"
        );
        let row = &rows[0];
        assert_eq!(row.seq, 1);
        assert_eq!(row.retracted_at_ms, Some(1_700_000_060_000));
        assert_eq!(row.task.as_deref(), Some("remote-task"));
        assert!(row.summary.contains("42 bytes"));
        assert!(row.one_line().contains("[retracted 2023-11-14 22:14:20Z]"));
    }

    /// Story 19.16d AC5(d) (owner: EXPAND) — the retract mark reaches the JSONL
    /// export, and ONLY where it exists: an unmarked row's line is byte-for-byte
    /// what it was, which is what keeps a re-export of an unchanged journal
    /// byte-identical.
    ///
    /// **Mutant → RED:** emit `retractedAtMs` unconditionally (`null` on every
    /// unmarked row), or drop it from the marked row.
    #[test]
    fn the_retract_mark_reaches_the_export_only_where_it_exists() {
        let disclosure = room_entry(
            1,
            1_700_000_000_000,
            RoomEvent::PeerDisclosure {
                peer: Some(peer()),
                node: AgentId::from_validated("peer-response-node"),
                task: Some("remote-task".to_owned()),
                disclosed_bytes: 42,
                authorship: crate::domain::models::Authorship::Unknown,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
            },
        );
        let unmarked = fold_transparency([&disclosure]);
        let before = render_export(&unmarked);
        assert!(
            !before.contains("retractedAtMs"),
            "an unmarked row carries no key at all: {before}"
        );

        let retract = room_entry(
            2,
            1_700_000_060_000,
            RoomEvent::AutoResponseRetracted {
                target_seq: 1,
                retracted_at_ms: 1_700_000_060_000,
            },
        );
        let marked = fold_transparency([&disclosure, &retract]);
        let after = render_export(&marked);
        assert!(
            after.contains("\"retractedAtMs\":1700000060000"),
            "the marked row carries the same stamp `one_line()` renders: {after}"
        );
    }

    #[test]
    fn retract_fold_ignores_non_disclosure_target() {
        let entries = [
            room_entry(
                1,
                1_700_000_000_000,
                RoomEvent::RemoteEnvelopeAccepted {
                    rail: None,
                    peer: peer(),
                    node: AgentId::from_validated("a2a-in/peer/task"),
                    content_hash: ContentHash::from_bytes([0u8; 32]),
                    direction: Direction::Inbound,
                    task: Some("remote-task".to_owned()),
                },
            ),
            room_entry(
                2,
                1_700_000_060_000,
                RoomEvent::AutoResponseRetracted {
                    target_seq: 1,
                    retracted_at_ms: 1_700_000_060_000,
                },
            ),
        ];

        let rows = fold_transparency(&entries);
        assert_eq!(rows.len(), 1, "retraction entries never render rows");
        assert_eq!(rows[0].kind, TransparencyKind::Accepted);
        assert_eq!(rows[0].retracted_at_ms, None);
    }

    #[test]
    fn transparency_prefers_persisted_task_and_only_recovers_plain_legacy_suffixes() {
        for (node, expected) in [
            ("a2a-in/submitter/task-7", Some("task-7")),
            ("a2a/peer-x/task-9", Some("task-9")),
            // Production node ids encode both segments; their opaque task
            // segment is routing metadata, not an original remote task id.
            ("a2a-in/p-c3VibWl0dGVy/t-cmVtb3RlLXRhc2s", None),
        ] {
            let entry = room_entry(
                1,
                5,
                RoomEvent::RemoteEnvelopeAccepted {
                    rail: None,
                    peer: peer(),
                    node: AgentId::from_validated(node.to_owned()),
                    content_hash: ContentHash::from_bytes([0u8; 32]),
                    direction: Direction::Inbound,
                    task: None,
                },
            );
            let row = transparency_row(&entry).expect("accept projects");
            assert_eq!(row.task.as_deref(), expected);
        }

        let entry = room_entry(
            1,
            5,
            RoomEvent::RemoteEnvelopeAccepted {
                rail: None,
                peer: peer(),
                node: AgentId::from_validated("a2a-in/p-c3VibWl0dGVy/t-cmVtb3RlLXRhc2s".to_owned()),
                content_hash: ContentHash::from_bytes([0u8; 32]),
                direction: Direction::Inbound,
                task: Some("original-remote-task".to_owned()),
            },
        );
        assert_eq!(
            transparency_row(&entry)
                .expect("accept projects")
                .task
                .as_deref(),
            Some("original-remote-task")
        );
    }

    #[test]
    fn only_a2a_admission_gates_project() {
        let deferred = |gate: &str| {
            room_entry(
                1,
                5,
                RoomEvent::AdmissionDeferred {
                    coordinator: AgentId::root(),
                    spoke: "peer".to_owned(),
                    gate: gate.to_owned(),
                    principal: None,
                },
            )
        };
        assert_eq!(
            transparency_row(&deferred("a2a-inbound-approval:t1")).map(|r| r.kind),
            Some(TransparencyKind::AwaitingApproval)
        );
        assert_eq!(
            transparency_row(&deferred("a2a-status-query:t1")).map(|r| r.kind),
            Some(TransparencyKind::StatusQueried)
        );
        // A supervisor flood-control defer is not an A2A disclosure.
        assert!(transparency_row(&deferred("fork-join-rate")).is_none());
    }

    #[test]
    fn peer_disclosure_projects_as_an_outbound_distinct_row() {
        let entry = room_entry(
            7,
            5,
            RoomEvent::PeerDisclosure {
                peer: Some(peer()),
                node: AgentId::from_validated("a2a-in/p-peer/t-task".to_owned()),
                task: Some("remote-task".to_owned()),
                disclosed_bytes: 42,
                authorship: crate::domain::models::Authorship::Unknown,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
            },
        );
        let row = transparency_row(&entry).expect("disclosure projects");
        assert_eq!(row.direction, Direction::Outbound);
        assert_eq!(row.kind, TransparencyKind::Disclosed);
        assert_eq!(row.task.as_deref(), Some("remote-task"));
        assert_eq!(row.peer, peer().as_str());
        assert_eq!(row.summary, "disclosed result to peer (42 bytes)");
        assert_eq!(row.kind.glyph(), "⇢");
        assert_eq!(row.kind.label(), "disclosed");
        assert!(
            TransparencyFilter::parse("kind=disclosed")
                .expect("disclosed filter parses")
                .matches(&row)
        );
    }

    /// Regression: `flatten_batches` gives every record on an atomic
    /// `JournalRecord::Batch` line the SAME `seq`. A naive contiguity check
    /// would mark every parked-node journal structurally divergent.
    #[test]
    fn a_flattened_atomic_batch_is_not_a_sequence_gap() {
        let entries = vec![
            room_entry(1, 10, RoomEvent::Unrecognized),
            // One batch line, three flattened records, one shared seq.
            room_entry(2, 11, RoomEvent::Unrecognized),
            room_entry(2, 11, RoomEvent::Unrecognized),
            room_entry(2, 11, RoomEvent::Unrecognized),
            room_entry(3, 12, RoomEvent::Unrecognized),
        ];
        assert!(
            validate_replay_structure(&entries).is_empty(),
            "a shared batch seq is legal: {:?}",
            validate_replay_structure(&entries)
        );

        // …but a genuine gap after a batch is still caught.
        let mut torn = entries.clone();
        torn.pop();
        torn.push(room_entry(5, 13, RoomEvent::Unrecognized));
        assert!(matches!(
            validate_replay_structure(&torn).as_slice(),
            [StructuralDivergence::SequenceGap {
                expected: 3,
                found: 5
            }]
        ));
    }

    #[test]
    fn validate_replay_structure_detects_structural_divergence() {
        let clean = vec![
            room_entry(1, 10, RoomEvent::Unrecognized),
            room_entry(2, 11, RoomEvent::Unrecognized),
            room_entry(3, 12, RoomEvent::Unrecognized),
        ];
        assert!(validate_replay_structure(&clean).is_empty());

        // A line removed from the middle: seq is no longer contiguous.
        let truncated = vec![clean[0].clone(), clean[2].clone()];
        assert!(matches!(
            validate_replay_structure(&truncated).as_slice(),
            [StructuralDivergence::SequenceGap {
                expected: 2,
                found: 3
            }]
        ));

        // A timestamp edited backwards while seq advances — structurally
        // impossible for correct code, which is exactly why it is evidence.
        let mut tampered = clean.clone();
        tampered[2].recorded_at_ms = 1;
        assert!(matches!(
            validate_replay_structure(&tampered).as_slice(),
            [StructuralDivergence::TimestampDescent { seq: 3, .. }]
        ));
    }

    #[test]
    fn equal_millis_are_legal() {
        let entries = vec![
            room_entry(1, 10, RoomEvent::Unrecognized),
            room_entry(2, 10, RoomEvent::Unrecognized),
        ];
        assert!(validate_replay_structure(&entries).is_empty());
    }

    #[test]
    fn legacy_zero_is_legal_but_nonlegacy_timestamp_descents_are_not() {
        let legacy_then_earlier_wall_clock = vec![
            room_entry(1, 0, RoomEvent::Unrecognized),
            room_entry(2, -1, RoomEvent::Unrecognized),
        ];
        assert!(
            validate_replay_structure(&legacy_then_earlier_wall_clock).is_empty(),
            "zero is a legacy marker, not a persisted timestamp"
        );

        let descending_nonlegacy = vec![
            room_entry(1, 10, RoomEvent::Unrecognized),
            room_entry(2, 0, RoomEvent::Unrecognized),
            room_entry(3, 9, RoomEvent::Unrecognized),
        ];

        assert!(matches!(
            validate_replay_structure(&descending_nonlegacy).as_slice(),
            [StructuralDivergence::TimestampDescent { seq: 3, .. }]
        ));
    }
    #[test]
    fn provenance_snapshot_is_rendered_from_its_stored_value_not_recomputed() {
        use crate::domain::models::{
            InteractionPolicySnapshot, NotificationUrgency, PolicySource, Resolved, ResponseMode,
        };
        // A real, NON-default snapshot captured at decision time: a team urgency
        // floor raised the member's authored `queue` to `immediate`.
        let snapshot = InteractionPolicySnapshot {
            sender_label: None,
            message_type: crate::domain::models::SemanticMessageType::Unknown,
            response: Resolved {
                value: ResponseMode::NotifyAndWait,
                source: PolicySource::Default,
                individual: ResponseMode::NotifyAndWait,
                team: None,
            },
            notification: Resolved {
                value: NotificationUrgency::Immediate,
                source: PolicySource::TeamRaised {
                    file: ".rustain/team-policy.toml".to_owned(),
                },
                individual: NotificationUrgency::Queue,
                team: Some(NotificationUrgency::Immediate),
            },
        };
        let peer = crate::domain::models::PeerId::from_public_key(&[31u8; 32]).unwrap();
        let row = transparency_row(&room_entry(
            1,
            10,
            RoomEvent::PeerInteractionSurfaced {
                peer: Some(peer),
                node: crate::domain::models::AgentId::from_validated("node-provenance"),
                task: Some("task-provenance".to_owned()),
                notification: NotificationUrgency::Queue,
                provenance: snapshot,
            },
        ))
        .unwrap();
        // Re-rendering the SAME row must use its STORED snapshot. A mutant that
        // recomputes provenance at render time, or stamps every interaction with
        // the default snapshot, would lose the team-floor clause here.
        let before = render_export(std::slice::from_ref(&row));
        let after = render_export(std::slice::from_ref(&row));
        assert_eq!(
            before, after,
            "rendering must be a pure function of the stored row"
        );
        assert!(
            before.contains("raised from queue by team floor"),
            "the stored team-floor provenance must render: {before}"
        );
        assert!(before.contains("team-policy.toml"), "{before}");
        assert!(
            !before.contains("notification: immediate · via default"),
            "a stored non-default snapshot must not render as default: {before}"
        );
    }

    #[test]
    fn room_role_kinds_are_filterable_by_their_rendered_labels() {
        for kind in [
            TransparencyKind::RoomRoleGranted,
            TransparencyKind::RoomRoleRevoked,
        ] {
            let row = TransparencyRow {
                rail: None,
                seq: 1,
                recorded_at_ms: Some(1),
                retracted_at_ms: None,
                direction: Direction::Unknown,
                kind,
                peer: "peer-a".to_owned(),
                task: None,
                summary: "room role changed".to_owned(),
                provenance: None,
                principal_collapsed: false,
            };
            let spec = format!("kind={}", kind.label());
            assert!(
                TransparencyFilter::parse(&spec)
                    .expect("rendered room-role label must parse")
                    .matches(&row),
                "{spec} must select its row"
            );
        }
    }

    #[test]
    fn filters_reject_invalid_single_values_and_and_remaining_terms() {
        let row = TransparencyRow {
            rail: None,
            seq: 1,
            recorded_at_ms: Some(1),
            retracted_at_ms: None,
            direction: Direction::Inbound,
            kind: TransparencyKind::Accepted,
            peer: "peer-a".to_owned(),
            task: Some("task-a".to_owned()),
            summary: "accepted".to_owned(),
            provenance: None,
            principal_collapsed: false,
        };
        for spec in ["", " \t", "peer=", "direction=", "kind="] {
            assert!(
                TransparencyFilter::parse(spec).is_err(),
                "{spec:?} must fail"
            );
        }
        for spec in [
            "direction=inbound direction=inbound",
            "direction=inbound direction=outbound",
            "kind=accepted kind=accepted",
            "kind=accepted kind=refused",
        ] {
            assert!(
                TransparencyFilter::parse(spec).is_err(),
                "{spec:?} must reject a duplicate single-valued filter"
            );
        }
        assert!(
            TransparencyFilter::parse("peer-a accepted")
                .expect("multiple bare terms parse")
                .matches(&row)
        );
        assert!(
            !TransparencyFilter::parse("missing accepted")
                .expect("multiple bare terms parse")
                .matches(&row),
            "multiple bare terms are ANDed rather than overwritten"
        );
        assert!(
            !TransparencyFilter::parse("peer=peer peer=other")
                .expect("repeated peer terms parse")
                .matches(&row),
            "repeated peer terms are ANDed rather than overwritten"
        );
    }

    #[test]
    fn export_is_one_line_per_row_and_regenerates_identically() {
        let rows = fold_transparency(&[
            room_entry(
                1,
                1_700_000_000_000,
                RoomEvent::RemoteEnvelopeAccepted {
                    rail: None,
                    peer: peer(),
                    node: AgentId::from_validated("a2a-in/s/t-1".to_owned()),
                    content_hash: ContentHash::from_bytes([0u8; 32]),
                    direction: Direction::Inbound,
                    task: Some("inbound-task".to_owned()),
                },
            ),
            room_entry(
                2,
                1_700_000_000_001,
                RoomEvent::RemoteEnvelopeRejected {
                    rail: None,
                    peer: peer(),
                    reason: RejectReason::Policy {
                        detail: "policy".to_owned(),
                    },
                    direction: Direction::Outbound,
                    task: Some("outbound-task".to_owned()),
                },
            ),
        ]);
        let first = render_export(&rows);
        assert_eq!(first.lines().count(), 2);
        assert_eq!(first, render_export(&rows));
        assert!(first.contains("\"direction\":\"inbound\""));
        assert!(first.contains("\"direction\":\"outbound\""));
        assert!(first.contains("\"structural_replay\""));
    }

    #[test]
    fn journal_provenance_defaults_preserve_disclosure_and_reply_serialization() {
        use crate::domain::models::{
            Authorship, ItemAddress, ItemId, ReplyKind, ReplyTurnId, SendAuthorization, TurnAddress,
        };
        let address = ItemAddress::from_a2a_ingress(peer(), ItemId::from_replay("ri_question"));
        let disclosure = RoomEvent::PeerDisclosure {
            peer: Some(peer()),
            node: AgentId::root(),
            task: None,
            disclosed_bytes: 4,
            authorship: Authorship::Unknown,
            send_authorization: SendAuthorization::Unknown,
        };
        let reply = RoomEvent::RecipientItemReplied {
            retro: None,
            address: TurnAddress::answering(&address, ReplyTurnId::from_replay("rr_answer")),
            answers: address.item().clone(),
            content: "body".to_owned(),
            authorship: Authorship::Unknown,
            send_authorization: SendAuthorization::Unknown,
            kind: ReplyKind::Answer,
            via_node: None,
            status: None,
        };
        for event in [disclosure, reply] {
            let is_reply = matches!(&event, RoomEvent::RecipientItemReplied { .. });
            let encoded = serde_json::to_value(&event).unwrap();
            assert!(encoded.get("send_authorization").is_none());
            assert_eq!(encoded.get("authorship").is_some(), is_reply);
            if is_reply {
                assert_eq!(encoded["authorship"], "unknown");
            }
            let mut legacy = encoded.clone();
            legacy.as_object_mut().unwrap().remove("authorship");
            let decoded: RoomEvent = serde_json::from_value(legacy.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
            legacy["authorship"] = serde_json::json!("future-composer");
            legacy["send_authorization"] = serde_json::json!("future-send-decision");
            let decoded: RoomEvent = serde_json::from_value(legacy).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn act_tags_report_composition_and_authorization_independently() {
        use crate::domain::models::{
            Authorship, DispatchAct, ItemAddress, ItemId, ReplyKind, ReplyTurnId,
            SendAuthorization, TurnAddress,
        };

        let address = ItemAddress::from_a2a_ingress(peer(), ItemId::from_replay("ri_question"));
        for authorship in [
            Authorship::HumanWritten,
            Authorship::AgentComposed,
            Authorship::Unknown,
        ] {
            for send_authorization in [
                SendAuthorization::HumanDecided,
                SendAuthorization::Automatic,
                SendAuthorization::Unknown,
            ] {
                let events = [
                    RoomEvent::RemoteEnvelopeDispatched {
                        peer: peer(),
                        task: None,
                        bytes: 4,
                        act: DispatchAct::Task,
                        content_hash: None,
                        endpoint: None,
                        action: None,
                        authorship,
                        send_authorization,
                    },
                    RoomEvent::PeerDisclosure {
                        peer: Some(peer()),
                        node: AgentId::root(),
                        task: None,
                        disclosed_bytes: 4,
                        authorship,
                        send_authorization,
                    },
                    RoomEvent::RecipientItemReplied {
                        retro: None,
                        address: TurnAddress::answering(
                            &address,
                            ReplyTurnId::from_replay("rr_answer"),
                        ),
                        answers: address.item().clone(),
                        content: "body".to_owned(),
                        authorship,
                        send_authorization,
                        kind: ReplyKind::Answer,
                        via_node: None,
                        status: None,
                    },
                ];
                for event in events {
                    let row = transparency_row(&room_entry(1, 1, event)).unwrap();
                    let suffix = format!(
                        "{}{}",
                        if authorship == Authorship::AgentComposed {
                            " [agent-composed]"
                        } else {
                            ""
                        },
                        if send_authorization == SendAuthorization::Automatic {
                            " [auto-sent]"
                        } else {
                            ""
                        },
                    );
                    assert_eq!(
                        row.summary.contains("[agent-composed]"),
                        authorship == Authorship::AgentComposed
                    );
                    assert_eq!(
                        row.summary.contains("[auto-sent]"),
                        send_authorization == SendAuthorization::Automatic
                    );
                    assert!(row.summary.ends_with(&suffix), "{}", row.summary);
                }
                let retract = RoomEvent::RemoteEnvelopeDispatched {
                    peer: peer(),
                    task: None,
                    bytes: 4,
                    act: DispatchAct::ItemRetract {
                        item: "ri_question".to_owned(),
                    },
                    content_hash: None,
                    endpoint: None,
                    action: None,
                    authorship,
                    send_authorization,
                };
                assert_eq!(
                    transparency_row(&room_entry(1, 1, retract))
                        .unwrap()
                        .summary,
                    "item retract sent to peer (4 bytes) — item ri_question"
                );
            }
        }
    }

    #[test]
    fn format_unix_millis_is_utc_civil() {
        assert_eq!(format_unix_millis(0), "1970-01-01 00:00:00Z");
        assert_eq!(
            format_unix_millis(1_700_000_000_000),
            "2023-11-14 22:13:20Z"
        );
    }

    /// Story 19.16f AC5(b) — every journal line written before `act` existed
    /// still replays, as a task dispatch with its byte-identical summary; a
    /// new task row serializes without the field; and a retract row folds to
    /// its own summary, never "task dispatched".
    ///
    /// **Mutant `M21` → RED:** delete `#[serde(default)]` from `act` — the
    /// pre-change line no longer deserializes. **Positive control:** a line
    /// WITH `act: item_retract` folds to the retract summary.
    #[test]
    fn a_pre_change_dispatch_line_replays_as_a_task_and_a_retract_row_says_what_it_sent() {
        use crate::domain::models::DispatchAct;

        let peer_json = serde_json::to_string(&peer()).expect("peer id serializes");
        let literal = format!(
            r#"{{"event":"remote_envelope_dispatched","peer":{peer_json},"task":"t-1","bytes":4}}"#
        );
        let event: RoomEvent =
            serde_json::from_str(&literal).expect("a pre-19.16f dispatch line still replays");
        let RoomEvent::RemoteEnvelopeDispatched { act, .. } = &event else {
            panic!("{event:?}");
        };
        assert_eq!(*act, DispatchAct::Task);
        let row =
            transparency_row(&room_entry(1, 1_700_000_000_000, event.clone())).expect("projects");
        assert_eq!(row.summary, "task dispatched to peer (4 bytes)");
        assert_eq!(
            serde_json::to_string(&event).expect("serializes"),
            literal,
            "a task row is written byte-identically to every line before the field"
        );

        let retract = format!(
            r#"{{"event":"remote_envelope_dispatched","peer":{peer_json},"task":"t-1","bytes":17,"act":{{"kind":"item_retract","item":"ri_x"}}}}"#
        );
        let event: RoomEvent = serde_json::from_str(&retract).expect("retract row");
        let row = transparency_row(&room_entry(2, 1_700_000_000_000, event)).expect("projects");
        assert_eq!(row.kind, TransparencyKind::Dispatched);
        assert_eq!(
            row.summary,
            "item retract sent to peer (17 bytes) — item ri_x"
        );
    }
}
