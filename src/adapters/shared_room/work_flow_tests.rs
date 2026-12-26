//! The work tools and the answer to a proposal, through a real host over a room of version 5
//! (Story 28.3): what the model is told it posted, the item label of a proposal, and the
//! answer a discussion's opener gives.

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;

use super::tool::RoomTool;
use super::view::{PostKind, RoomView, ViewAudience};
use super::work_tool::WorkTool;
use super::{Budget, NewItem, NewRoom, RoomAction, RoomHost};
use crate::adapters::tui::room_record::proposals_for_me;
use crate::domain::clock::MockClock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, ArtifactId, EvidenceArtifact, TurnRoute};
use crate::domain::ports::{ArtifactError, ArtifactStore};

const SESSION: &str = "session-kira";

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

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

/// An artifact store that holds one body, whatever id is asked for.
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

struct Rig {
    _data: tempfile::TempDir,
    host: Arc<RoomHost>,
}

/// The creator's host, with a room of the newest version made, and an artifact to give.
fn rig() -> Rig {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    let host = Arc::new(RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ));
    host.create(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: tokens(100_000),
            own_limit: tokens(5_000),
        },
    )
    .expect("the room is made");
    assert!(host.bind_artifacts(Arc::new(OneBody(b"the report".to_vec()))));
    Rig { _data: data, host }
}

impl Rig {
    fn view(&self) -> RoomView {
        self.host
            .view_for(SESSION, ViewAudience::Writer)
            .expect("the view reads")
    }

    fn act(&self, action: RoomAction) -> RoomView {
        self.host
            .apply(&WriterLease::authenticated(1), SESSION, action)
            .expect("the action is taken")
    }
}

fn work_tool(rig: &Rig) -> WorkTool {
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));
    tool
}

async fn call(tool: &WorkTool, input: serde_json::Value) -> String {
    let outcome = tool
        .execute("t1", input, Some(TurnRoute::Interactive), SESSION)
        .await
        .expect("a result");
    assert!(!outcome.is_error, "{}", outcome.content);
    outcome.content
}

fn artifact() -> String {
    super::Hash32::of(b"the report").to_hex()
}

/// What the model is told it did names the item and the contribution as the room shows them,
/// so that its next call can use them.
#[tokio::test(flavor = "multi_thread")]
async fn the_work_tool_answers_with_the_labels_the_room_shows() {
    let rig = rig();
    let tool = work_tool(&rig);

    let posted = call(
        &tool,
        serde_json::json!({"action": "post_item", "domain": "general", "title": "Write it"}),
    )
    .await;
    let view = rig.view();
    let [item] = view.items.as_slice() else {
        panic!("one item: {:?}", view.items);
    };
    assert!(
        posted.starts_with(&format!("Posted item {}. ", item.label)),
        "{posted}"
    );

    let took = call(
        &tool,
        serde_json::json!({"action": "take", "item": item.label}),
    )
    .await;
    assert!(
        took.starts_with(&format!("Took item {}. ", item.label)),
        "{took}"
    );

    let gave = call(
        &tool,
        serde_json::json!({
            "action": "contribute",
            "item": item.label,
            "artifact": artifact(),
            "summary": "the report",
            "product": "report",
        }),
    )
    .await;
    let view = rig.view();
    let [contribution] = view.contributions.as_slice() else {
        panic!("one contribution: {:?}", view.contributions);
    };
    assert!(
        gave.starts_with(&format!(
            "Contributed {} to item {}. ",
            contribution.label, item.label
        )),
        "{gave}"
    );
}

/// A proposal names an item by the label the room shows, and the proposal is about that item.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_names_its_item_by_label() {
    let rig = rig();
    let view = rig.act(RoomAction::PostItems {
        items: vec![NewItem {
            domain: "general".to_owned(),
            title: "Write it".to_owned(),
        }],
    });
    let item = view.items[0].clone();
    let tool = RoomTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));

    let outcome = tool
        .execute(
            "t1",
            serde_json::json!({"kind": "proposal", "discussion": item.label, "note": "done?"}),
            Some(TurnRoute::Interactive),
            SESSION,
        )
        .await
        .expect("a result");
    assert!(!outcome.is_error, "{}", outcome.content);
    let proposals: Vec<_> = rig
        .view()
        .posts
        .into_iter()
        .filter(|post| post.kind == PostKind::Proposal)
        .collect();
    let [proposal] = proposals.as_slice() else {
        panic!("one proposal: {proposals:?}");
    };
    assert_eq!(proposal.item, Some(item.entry));
    assert_eq!(proposal.reply_to, Some(item.entry));
}

/// The opener's answer to a proposal shows as an answer in the record, and a proposal that was
/// answered is no longer a card.
#[test]
fn an_answered_proposal_is_an_answer_in_the_view_and_no_longer_a_card() {
    let rig = rig();
    let view = rig.act(RoomAction::PostItems {
        items: vec![NewItem {
            domain: "general".to_owned(),
            title: "Write it".to_owned(),
        }],
    });
    let item = view.items[0].entry;
    rig.host
        .agent_say(
            SESSION,
            super::AgentSay::Proposal {
                discussion: item,
                note: None,
            },
        )
        .expect("the mediator proposes");
    let view = rig.view();
    let proposal = view
        .posts
        .iter()
        .find(|post| post.kind == PostKind::Proposal)
        .expect("the proposal is shown")
        .entry;
    assert_eq!(proposals_for_me(&view).len(), 1, "the opener is asked");

    let view = rig.act(RoomAction::CloseDiscussion {
        item,
        proposal: Some(proposal),
        kept: true,
    });
    let answers: Vec<_> = view
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Answer)
        .collect();
    let [answer] = answers.as_slice() else {
        panic!("one answer: {answers:?}");
    };
    assert_eq!(answer.reply_to, Some(proposal));
    assert_eq!(answer.item, Some(item));
    assert_eq!(answer.text, "kept");
    assert!(proposals_for_me(&view).is_empty(), "answered: no card");
}
