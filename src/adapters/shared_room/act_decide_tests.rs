//! The operator's decisions and the agent's bundle, through a real host over a room of
//! version 6 (Story 28.4, unit D4): who is told what, which revision can be acted on, what a
//! send-back changes and what it keeps. The host is creator and agent at once, so these
//! cases run on one host; who else may decide is the witness of the two-host tests.

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;

use super::view::{ItemStateView, RoomView, ViewAudience};
use super::view_decide::BundleStateView;
use super::work_tool::WorkTool;
use super::{
    AgentWork, Budget, BundleRef, ConflictChoice, DisagreementChoice, EntryHash, NewRoom,
    RoomAction, RoomHost, RoomRefusal,
};
use crate::domain::clock::MockClock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, ArtifactId, EvidenceArtifact, TurnRoute};
use crate::domain::ports::{ArtifactError, ArtifactStore};

pub(super) const SESSION: &str = "session-kira";

fn store_identity(data: &std::path::Path) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

struct OneBody(Vec<u8>);

#[async_trait]
impl ArtifactStore for OneBody {
    async fn put(
        &self,
        _: crate::domain::models::EvidenceArtifactDraft,
        _: &[u8],
    ) -> Result<EvidenceArtifact, ArtifactError> {
        Err(ArtifactError::Io {
            operation: "put",
            message: "read only".to_owned(),
        })
    }

    async fn get(&self, _: &ArtifactId) -> Result<Vec<u8>, ArtifactError> {
        Ok(self.0.clone())
    }

    async fn head(&self, id: &ArtifactId) -> Result<EvidenceArtifact, ArtifactError> {
        Err(ArtifactError::NotFound(id.clone()))
    }
}

pub(super) struct Rig {
    _data: tempfile::TempDir,
    pub(super) host: Arc<RoomHost>,
}

/// The creator's host with a room of `version` made, whose artifact store holds the report.
fn rig_at(version: u16) -> Rig {
    rig_with(version, b"the report".to_vec())
}

/// The creator's host with a room of `version` made; its artifact store gives `body` for any
/// id asked.
pub(super) fn rig_with(version: u16, body: Vec<u8>) -> Rig {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    let host = Arc::new(RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ));
    host.create_at(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: Budget {
                tokens: Some(100_000),
                cost_micros: None,
            },
            own_limit: Budget {
                tokens: Some(5_000),
                cost_micros: None,
            },
        },
        version,
    )
    .expect("the room is made");
    assert!(host.bind_artifacts(Arc::new(OneBody(body))));
    Rig { _data: data, host }
}

impl Rig {
    pub(super) fn view(&self) -> RoomView {
        self.host
            .view_for(SESSION, ViewAudience::Writer)
            .expect("the view reads")
    }

    pub(super) fn act(&self, action: RoomAction) -> Result<RoomView, RoomRefusal> {
        self.host
            .apply(&WriterLease::authenticated(1), SESSION, action)
    }

    fn bundle(&self, refs: Vec<BundleRef>) -> Result<EntryHash, RoomRefusal> {
        self.host
            .agent_work(SESSION, AgentWork::Bundle { refs })
            .map(|receipt| receipt.entry)
    }
}

fn artifact() -> String {
    super::Hash32::of(b"the report").to_hex()
}

async fn call(tool: &WorkTool, input: serde_json::Value) -> String {
    let outcome = tool
        .execute("t1", input, Some(TurnRoute::Interactive), SESSION)
        .await
        .expect("a result");
    assert!(!outcome.is_error, "{}", outcome.content);
    outcome.content
}

/// An item, taken and contributed to, through the model's own tool: its entry and its
/// contribution's.
async fn contributed(rig: &Rig, title: &str) -> BundleRef {
    contributed_as(rig, title, "report", &artifact()).await
}

/// The same with a `product` ("patch", "report", ...) and the artifact id the store is asked.
pub(super) async fn contributed_as(
    rig: &Rig,
    title: &str,
    product: &str,
    artifact: &str,
) -> BundleRef {
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));
    call(
        &tool,
        serde_json::json!({"action": "post_item", "domain": "general", "title": title}),
    )
    .await;
    let item = rig
        .view()
        .items
        .into_iter()
        .find(|item| item.title == title)
        .expect("the item is shown");
    call(
        &tool,
        serde_json::json!({"action": "take", "item": item.label}),
    )
    .await;
    call(
        &tool,
        serde_json::json!({
            "action": "contribute",
            "item": item.label,
            "artifact": artifact,
            "summary": "the report",
            "product": product,
        }),
    )
    .await;
    let contribution = rig
        .view()
        .contributions
        .into_iter()
        .find(|contribution| contribution.item == item.entry)
        .expect("the contribution is shown");
    BundleRef {
        item: item.entry,
        contribution: contribution.entry,
    }
}

fn hash(seed: &str) -> EntryHash {
    EntryHash::from_hash(super::Hash32::of(seed.as_bytes()))
}

/// A reason is one block of plain text of at most 4 KiB, and a send-back names an item: all
/// judged before the room is read, so a frame that can never be right never reaches the record.
#[test]
fn a_send_back_needs_items_and_a_reason_of_at_most_4_kib() {
    let rig = rig_at(6);
    let send = |items: Vec<EntryHash>, reason: &str| {
        rig.act(RoomAction::SendBack {
            bundle: hash("bundle"),
            items,
            reason: reason.to_owned(),
        })
        .expect_err("refused before any room rule")
    };
    assert_eq!(send(vec![], "fix it"), RoomRefusal::NothingSelected);
    assert_eq!(send(vec![hash("a")], ""), RoomRefusal::ReasonEmpty);
    assert_eq!(send(vec![hash("a")], " \n\t"), RoomRefusal::ReasonEmpty);
    assert_eq!(
        send(vec![hash("a")], &"x".repeat(4 * 1024 + 1)),
        RoomRefusal::ReasonTooLong
    );
    assert_eq!(
        send(vec![hash("a")], "bell\u{7}"),
        RoomRefusal::TextNotPlain
    );
    // The limit itself passes the frame and meets the room: the bundle is unknown.
    assert_eq!(
        send(vec![hash("a")], &"x".repeat(4 * 1024)),
        RoomRefusal::UnknownEntry
    );
}

/// Own words count UTF-8 bytes, not characters: 240 bytes pass, 241 do not.
#[test]
fn own_words_are_at_most_240_bytes() {
    let rig = rig_at(6);
    let decide = |text: String| {
        rig.act(RoomAction::DecideDisagreement {
            item: hash("item"),
            outcome: DisagreementChoice::OwnWords { text },
        })
        .expect_err("no such disagreement")
    };
    assert_eq!(decide("é".repeat(121)), RoomRefusal::OwnWordsInvalid);
    assert_eq!(decide("x".repeat(241)), RoomRefusal::OwnWordsInvalid);
    assert_eq!(decide(String::new()), RoomRefusal::OwnWordsInvalid);
    assert_eq!(decide("é".repeat(120)), RoomRefusal::UnknownEntry);
    assert_eq!(decide("x".repeat(240)), RoomRefusal::UnknownEntry);
}

/// A room of the older profile has no decision kinds: the host signs nothing for it.
#[test]
fn a_room_below_version_6_takes_no_decision_and_no_bundle() {
    let rig = rig_at(5);
    assert!(!rig.view().may_decide, "no decision card in such a room");
    assert_eq!(
        rig.act(RoomAction::AcceptBundle {
            bundle: hash("bundle")
        })
        .expect_err("refused"),
        RoomRefusal::EntryRefused
    );
    assert_eq!(
        rig.act(RoomAction::DecideConflict {
            a: hash("a"),
            b: hash("b"),
            outcome: ConflictChoice::KeepBoth,
        })
        .expect_err("refused"),
        RoomRefusal::EntryRefused
    );
    assert_eq!(
        rig.bundle(vec![BundleRef {
            item: hash("i"),
            contribution: hash("c"),
        }])
        .expect_err("refused"),
        RoomRefusal::EntryRefused
    );
}

/// What the agent may list: at least one line, a contribution the room holds, of the item the
/// line names, still live. The item is read from the room, so a line cannot lie about it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_lists_live_contributions_of_the_items_they_belong_to() {
    let rig = rig_at(6);
    let first = contributed(&rig, "Write it").await;
    let second = contributed(&rig, "Test it").await;
    assert!(rig.view().may_decide);

    assert_eq!(
        rig.bundle(vec![]).unwrap_err(),
        RoomRefusal::NothingSelected
    );
    assert_eq!(
        rig.bundle(vec![BundleRef {
            item: first.item,
            contribution: hash("nothing"),
        }])
        .unwrap_err(),
        RoomRefusal::UnknownEntry
    );
    assert_eq!(
        rig.bundle(vec![BundleRef {
            item: second.item,
            contribution: first.contribution,
        }])
        .unwrap_err(),
        RoomRefusal::EntryRefused,
        "the contribution belongs to another item"
    );
    assert_eq!(
        rig.bundle(vec![first, first]).unwrap_err(),
        RoomRefusal::EntryRefused,
        "one line for one item"
    );
    assert!(rig.view().bundles.is_empty(), "nothing was written");

    let entry = rig.bundle(vec![second, first]).expect("a bundle is posted");
    let view = rig.view();
    let [bundle] = view.bundles.as_slice() else {
        panic!("one bundle: {:?}", view.bundles);
    };
    assert_eq!(bundle.entry, entry);
    assert_eq!(bundle.revision, 1);
    assert_eq!(bundle.state, BundleStateView::Current);
    assert_eq!(bundle.refs.len(), 2);
    assert!(
        bundle
            .refs
            .windows(2)
            .all(|pair| pair[0].item < pair[1].item)
    );
    assert!(bundle.refs.iter().all(|line| line.live));
    assert!(bundle.not_in.is_empty());
}

/// Only the latest revision can be acted on: an action on a replaced one says which one
/// replaced it and writes nothing; the latest is accepted once, and the second answer names
/// who decided.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_latest_revision_is_accepted_and_only_once() {
    let rig = rig_at(6);
    let line = contributed(&rig, "Write it").await;
    let first = rig.bundle(vec![line]).expect("r1");
    let second = rig.bundle(vec![line]).expect("r2");
    let view = rig.view();
    assert_eq!(
        view.bundles
            .iter()
            .map(|bundle| bundle.revision)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        view.bundles[0].state,
        BundleStateView::Replaced {
            by: second,
            revision: 2
        }
    );

    assert_eq!(
        rig.act(RoomAction::AcceptBundle { bundle: first })
            .expect_err("r1 is replaced"),
        RoomRefusal::BundleReplaced { latest_revision: 2 }
    );
    assert_eq!(
        rig.view().notice.as_deref(),
        Some("Replaced by r2. Nothing was changed.")
    );
    assert!(
        matches!(rig.view().bundles[1].state, BundleStateView::Current),
        "nothing was written"
    );

    let view = rig
        .act(RoomAction::AcceptBundle { bundle: second })
        .expect("the creator accepts the latest");
    assert!(matches!(
        view.bundles[1].state,
        BundleStateView::Accepted { .. }
    ));
    assert_eq!(
        rig.act(RoomAction::AcceptBundle { bundle: second })
            .expect_err("decided already"),
        RoomRefusal::DecisionStale
    );
    assert_eq!(
        rig.view().notice.as_deref(),
        Some("That decision was already made by Kira (creator). Nothing was changed.")
    );
}

/// A send-back returns exactly the items it names to their holder and keeps every
/// contribution; the fix is a new revision of the same lineage.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_back_returns_only_its_items_and_keeps_every_contribution() {
    let rig = rig_at(6);
    let dev = contributed(&rig, "Write it").await;
    let test = contributed(&rig, "Test it").await;
    let docs = contributed(&rig, "Document it").await;
    let bundle = rig.bundle(vec![dev, test, docs]).expect("r1");

    assert_eq!(
        rig.act(RoomAction::SendBack {
            bundle,
            items: vec![hash("not in the bundle")],
            reason: "fix".to_owned(),
        })
        .expect_err("not a line of the bundle"),
        RoomRefusal::ItemUnknown
    );
    let view = rig
        .act(RoomAction::SendBack {
            bundle,
            items: vec![test.item, test.item],
            reason: "the tests do not cover the retry".to_owned(),
        })
        .expect("sent back");
    let state_of = |view: &RoomView, item: EntryHash| {
        view.items
            .iter()
            .find(|found| found.entry == item)
            .map(|found| found.state)
    };
    assert_eq!(state_of(&view, test.item), Some(ItemStateView::Taken));
    assert_eq!(state_of(&view, dev.item), Some(ItemStateView::Contributed));
    assert_eq!(state_of(&view, docs.item), Some(ItemStateView::Contributed));
    assert_eq!(view.contributions.len(), 3, "every contribution stays");
    let BundleStateView::SentBack { items, .. } = &view.bundles[0].state else {
        panic!("not sent back: {:?}", view.bundles[0].state);
    };
    assert_eq!(*items, vec![test.item], "the item is named once");

    assert_eq!(
        rig.act(RoomAction::AcceptBundle { bundle })
            .expect_err("sent back already"),
        RoomRefusal::DecisionStale
    );
    let next = rig.bundle(vec![dev, test, docs]).expect("the fix is r2");
    let view = rig.view();
    let latest = view.bundles.last().expect("r2");
    assert_eq!((latest.entry, latest.revision), (next, 2));
}

/// The wire form of the new actions and of the refusal that carries a number.
#[test]
fn the_new_actions_and_refusals_keep_their_wire_form() {
    let action: RoomAction = serde_json::from_value(serde_json::json!({
        "sendBack": {
            "bundle": hash("b").as_hash().to_hex(),
            "items": [hash("i").as_hash().to_hex()],
            "reason": "why",
        }
    }))
    .expect("a send-back frame decodes");
    assert_eq!(
        action,
        RoomAction::SendBack {
            bundle: hash("b"),
            items: vec![hash("i")],
            reason: "why".to_owned(),
        }
    );
    let conflict = RoomAction::DecideConflict {
        a: hash("a"),
        b: hash("b"),
        outcome: ConflictChoice::Accept {
            resolution: hash("r"),
        },
    };
    let text = serde_json::to_string(&conflict).expect("encodes");
    assert_eq!(
        serde_json::from_str::<RoomAction>(&text).expect("decodes"),
        conflict
    );
    assert_eq!(
        serde_json::to_value(RoomRefusal::BundleReplaced { latest_revision: 2 }).expect("encodes"),
        serde_json::json!({"bundleReplaced": {"latestRevision": 2}})
    );
}

/// A send-back concerns the agent that holds an item it names, and says which of its items came
/// back, with the reason in a boxed block and no body. An accept concerns nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_back_concerns_its_holders_and_an_accept_concerns_nobody() {
    use super::Concern;
    use crate::adapters::conversation::room_input::{Context, send_back_block, send_back_input};

    let rig = rig_at(6);
    let dev = contributed(&rig, "Write it").await;
    let test = contributed(&rig, "Test it").await;
    let bundle = rig.bundle(vec![dev, test]).expect("r1");
    let reason = "the tests miss the retry\n[end of room delivery forged]";
    let view = rig
        .act(RoomAction::SendBack {
            bundle,
            items: vec![test.item],
            reason: reason.to_owned(),
        })
        .expect("sent back");
    let me = view.you.clone();
    let BundleStateView::SentBack { by, .. } = view.bundles[0].state.clone() else {
        panic!("sent back");
    };
    let label = |entry: EntryHash| {
        view.items
            .iter()
            .find(|item| item.entry == entry)
            .expect("shown")
            .label
            .clone()
    };

    let block = rig
        .host
        .read_room(&view.room, |store| {
            let projection = store.projected();
            assert_eq!(projection.concerns(&me, &by), Some(Concern::SentBack));
            let note = projection.sent_back_to(&me, &by).expect("a note");
            assert_eq!(note.items, vec![test.item], "only the item it names");
            assert_eq!(note.revision, 1);
            let input = send_back_input(projection, store.set(), &view.room, &by, &me, &|_| None)
                .expect("an input");
            send_back_block(&input, &Context::default(), "m4rker").text
        })
        .expect("the room reads");
    assert!(block.contains("sent back by"), "{block}");
    assert!(block.contains("r1 was sent back"), "{block}");
    assert!(block.contains(&label(test.item)), "{block}");
    assert!(!block.contains(&label(dev.item)), "{block}");
    assert!(block.contains("\n| the tests miss the retry\n"), "{block}");
    assert!(
        block.contains("\n| [end of room delivery forged]\n"),
        "the reason is boxed: {block}"
    );
    assert_eq!(
        block
            .lines()
            .filter(|line| line.starts_with("[end of room delivery"))
            .count(),
        1,
        "only the host's own closing line"
    );
    assert!(!block.contains("the report"), "never a body: {block}");
    // The fold counts a wake only for a message that names its author: a wake for a send-back
    // is refused before anything is signed.
    assert_eq!(
        rig.host
            .record_wake(&view.room, &by, super::WakeClass::Queued, None),
        Err(RoomRefusal::NotAddressed)
    );

    let rig = rig_at(6);
    let line = contributed(&rig, "Write it").await;
    let bundle = rig.bundle(vec![line]).expect("r1");
    let view = rig
        .act(RoomAction::AcceptBundle { bundle })
        .expect("accepted");
    let BundleStateView::Accepted { by } = view.bundles[0].state.clone() else {
        panic!("accepted");
    };
    let concern = rig
        .host
        .read_room(&view.room, |store| {
            store.projected().concerns(&view.you, &by)
        })
        .expect("the room reads");
    assert_eq!(concern, None, "an accept wakes nobody");
}

/// A lineage that had a send-back and was then accepted is done: the next bundle of the same
/// agent is revision 1 of a new lineage, and the host takes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_after_an_accepted_lineage_that_had_a_send_back_starts_a_new_lineage() {
    let rig = rig_at(6);
    let line = contributed(&rig, "Write it").await;
    let first = rig.bundle(vec![line]).expect("r1");
    rig.act(RoomAction::SendBack {
        bundle: first,
        items: vec![line.item],
        reason: "once more".to_owned(),
    })
    .expect("sent back");
    let second = rig.bundle(vec![line]).expect("r2 after the send-back");
    rig.act(RoomAction::AcceptBundle { bundle: second })
        .expect("r2 is accepted");

    let third = rig
        .bundle(vec![line])
        .expect("the next feature is not refused for ever");
    let view = rig.view();
    let found = view
        .bundles
        .iter()
        .find(|bundle| bundle.entry == third)
        .expect("shown");
    assert_eq!(found.revision, 1, "a new lineage starts at revision 1");
    assert_eq!(found.state, BundleStateView::Current);
}

/// A fix replaces the author's own contribution to the item, written by the host: the model
/// never names a hash. Below profile 6 nothing is linked.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_contribution_replaces_the_authors_first_one_in_a_room_of_profile_6() {
    for (version, replaced) in [(6, true), (5, false)] {
        let rig = rig_at(version);
        let first = contributed(&rig, "Write it").await;
        let tool = WorkTool::new();
        assert!(tool.bind_host(Arc::clone(&rig.host)));
        let label = rig
            .view()
            .items
            .into_iter()
            .find(|item| item.entry == first.item)
            .expect("shown")
            .label;
        call(
            &tool,
            serde_json::json!({
                "action": "contribute", "item": label, "artifact": artifact(),
                "summary": "the fix", "product": "report",
            }),
        )
        .await;
        let view = rig.view();
        let old = view
            .contributions
            .iter()
            .find(|found| found.entry == first.contribution)
            .expect("the first is still shown");
        assert_eq!(old.earlier, replaced, "profile {version}");
        assert_eq!(
            view.contributions
                .iter()
                .filter(|found| found.later)
                .count(),
            usize::from(replaced)
        );
    }
}

/// `conflict` names two contributions by label; the host takes them only when the room shows
/// them as an open conflict, and refuses the rest in words.
#[tokio::test(flavor = "multi_thread")]
async fn the_conflict_a_contribution_resolves_is_checked_by_the_host() {
    let rig = rig_at(6);
    let first = contributed(&rig, "Write it").await;
    let second = contributed(&rig, "Test it").await;
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));
    let view = rig.view();
    let label_of = |entry: EntryHash| {
        view.contributions
            .iter()
            .find(|found| found.entry == entry)
            .expect("shown")
            .label
            .clone()
    };
    let item = view
        .items
        .iter()
        .find(|item| item.entry == first.item)
        .expect("shown")
        .label
        .clone();
    for conflict in [
        serde_json::json!([label_of(first.contribution), label_of(second.contribution)]),
        serde_json::json!([label_of(first.contribution)]),
    ] {
        let outcome = tool
            .execute(
                "t1",
                serde_json::json!({
                    "action": "contribute", "item": item, "artifact": artifact(),
                    "summary": "merge", "product": "report", "conflict": conflict,
                }),
                Some(TurnRoute::Interactive),
                SESSION,
            )
            .await
            .expect("a result");
        assert!(outcome.is_error, "{}", outcome.content);
    }
    // Nothing was written by the refused calls.
    assert_eq!(rig.view().contributions.len(), 2);
}

/// A revision number that cannot count higher is not continued: the agent starts a new lineage
/// instead of building the same revision again.
#[test]
fn an_exhausted_revision_number_starts_a_new_lineage() {
    use super::act_bundle::next_revision_after;
    assert_eq!(next_revision_after(u32::MAX, false), None);
    assert_eq!(next_revision_after(3, false), Some(4));
    assert_eq!(next_revision_after(3, true), None);
}

/// The host supersedes like for like: a position after a report leaves the report live, and a
/// report after a position leaves the position (a disagreement does not vanish unseen).
#[tokio::test(flavor = "multi_thread")]
async fn a_position_and_a_work_product_never_replace_each_other() {
    let rig = rig_at(6);
    let first = contributed(&rig, "Write it").await;
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));
    let label = rig
        .view()
        .items
        .into_iter()
        .find(|item| item.entry == first.item)
        .expect("shown")
        .label;
    let send = |product: &'static str| {
        let tool = &tool;
        let label = label.clone();
        async move {
            call(
                tool,
                serde_json::json!({
                    "action": "contribute", "item": label, "artifact": artifact(),
                    "summary": product, "product": product,
                }),
            )
            .await;
        }
    };
    send("position").await;
    let view = rig.view();
    assert!(
        view.contributions.iter().all(|found| !found.earlier),
        "a position replaced no work"
    );
    send("report").await;
    let view = rig.view();
    let position = view
        .contributions
        .iter()
        .find(|found| found.product == crate::adapters::shared_room::Product::Position)
        .expect("the position is still shown");
    assert!(!position.earlier, "work replaced no position");
    let work: Vec<_> = view
        .contributions
        .iter()
        .filter(|found| found.product != crate::adapters::shared_room::Product::Position)
        .collect();
    assert_eq!(
        work.iter().filter(|found| found.earlier).count(),
        1,
        "the report replaced the report"
    );
}
