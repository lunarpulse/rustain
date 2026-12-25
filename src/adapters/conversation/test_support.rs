//! Test-only: a verified item of a local principal, entered through the types that exist.
//! No production caller can make one yet (27.1 and 27.2 add the front doors), so the
//! component tests do what their adapters will: build the item and hand it to the mailbox.

use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::domain::models::conversation_delivery::{
    ConversationItem, DeliveryIntent, DeliveryMode, DestinationBinding, GroupId, GroupMember,
    ItemParts, LocalPrincipal, MessageId, Origin, OwnedGroup, Principal, SessionIncarnation,
    ThreadId, VerifiedItem,
};
use crate::domain::services::conversation_mailbox::{IngestOutcome, IngestPolicy};

/// A verified item from the local session `sender`, shown to the writer as `alias`.
pub(crate) fn local_item(
    receiver: &ConversationReceiver,
    alias: &str,
    sender: &str,
    message: &str,
    body: &str,
) -> VerifiedItem {
    let item = ConversationItem::new(ItemParts {
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(message).unwrap(),
        mode: DeliveryMode::Steer,
        origin: Origin::peer(
            alias,
            Principal::Local(LocalPrincipal::parse(sender).unwrap()),
        ),
        source_incarnation: SessionIncarnation::from_bytes([77; 16]),
        destination: DestinationBinding {
            principal: Principal::Local(receiver.local().clone()),
            incarnation: receiver.incarnation(),
            grant: None,
        },
        body: body.to_owned(),
    })
    .expect("a valid item");
    VerifiedItem {
        item,
        valid_until_ms: receiver.now_ms() + 600_000,
    }
}

/// Hand a verified local item to the receiver's mailbox. `allow` is the receiving
/// writer's policy for unsolicited content from that session (hold by default).
pub(crate) fn inject_local(
    receiver: &ConversationReceiver,
    alias: &str,
    sender: &str,
    message: &str,
    body: &str,
    allow: bool,
) -> IngestOutcome {
    let verified = local_item(receiver, alias, sender, message, body);
    let now = receiver.now_ms();
    receiver.with_mailbox(|mailbox| {
        mailbox.ingest(
            verified,
            &IngestPolicy {
                allow_unsolicited: allow,
                deny: false,
                can_interrupt: false,
                hold_expected: false,
            },
            now,
        )
    })
}

/// The principal every owned child of the test session writes as.
pub(crate) const OWNED_PRINCIPAL: &str = "owned-tab1";

/// Where an owned group for `session` (the receiver's bound principal) is addressed.
pub(crate) fn owned_destination(
    receiver: &ConversationReceiver,
    session: &str,
) -> DestinationBinding {
    DestinationBinding {
        principal: Principal::Local(LocalPrincipal::parse(session).unwrap()),
        incarnation: receiver.incarnation(),
        grant: None,
    }
}

/// One owned child's queued result, valid for `lifetime_ms` from now.
pub(crate) fn owned_member(
    receiver: &ConversationReceiver,
    session: &str,
    message: &str,
    lifetime_ms: u64,
) -> GroupMember {
    use crate::domain::models::conversation_delivery::LocalAuthor;
    let principal = LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap();
    let destination = owned_destination(receiver, session);
    GroupMember::Item(VerifiedItem {
        item: ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("launch-1").unwrap(),
            message: MessageId::parse(message).unwrap(),
            mode: DeliveryMode::Queue,
            origin: Origin::local(LocalAuthor::OwnedChild("child-a".into()), principal),
            source_incarnation: destination.incarnation,
            destination,
            body: format!("result of {message}"),
        })
        .expect("a valid item"),
        valid_until_ms: receiver.now_ms() + lifetime_ms,
    })
}

/// An owned group for `session`, with the members in the order given.
pub(crate) fn owned_group(
    receiver: &ConversationReceiver,
    session: &str,
    id: &str,
    members: Vec<GroupMember>,
) -> OwnedGroup {
    OwnedGroup {
        id: GroupId::parse(id).unwrap(),
        destination: owned_destination(receiver, session),
        principal: LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap(),
        lineage_ref: "lineage-1".to_owned(),
        members,
    }
}
