//! The agent's `bundle` action of the work tool (Story 28.4, unit D6): it lists contributions by
//! the labels the room shows, answers that it decided nothing, and no action of the tool
//! decides, accepts or sends back.

use std::sync::Arc;

use super::Hash32;
use super::act_decide_tests::{SESSION, contributed_as, rig_with};
use super::view_decide::BundleStateView;
use super::work_tool::WorkTool;
use crate::domain::errors::ToolError;
use crate::domain::models::TurnRoute;

async fn run(tool: &WorkTool, input: serde_json::Value) -> Result<(String, bool), ToolError> {
    tool.execute("t1", input, Some(TurnRoute::Interactive), SESSION)
        .await
        .map(|result| (result.content, result.is_error))
}

#[test]
fn the_tool_offers_bundle_and_no_action_that_decides() {
    let definition = WorkTool::definition();
    let actions = definition.input_schema["properties"]["action"]["enum"]
        .as_array()
        .expect("an enum of actions")
        .iter()
        .map(|action| action.as_str().expect("a string"))
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        ["post_item", "take", "contribute", "read", "bundle"],
        "accept, send back and decide are the operator's, never a tool action"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_names_contributions_by_label_and_says_it_decided_nothing() {
    let report = Hash32::of(b"the report").to_hex();
    let rig = rig_with(6, b"the report".to_vec());
    let one = contributed_as(&rig, "Write it", "report", &report).await;
    let two = contributed_as(&rig, "Test it", "report", &report).await;
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));
    let view = rig.view();
    let label = |entry| {
        view.contributions
            .iter()
            .find(|found| found.entry == entry)
            .expect("shown")
            .label
            .clone()
    };

    let (answer, is_error) = run(
        &tool,
        serde_json::json!({
            "action": "bundle",
            "contributions": [label(two.contribution), label(one.contribution)],
        }),
    )
    .await
    .expect("a result");
    assert!(!is_error, "{answer}");
    assert!(answer.starts_with("Posted bundle r1 as entry "), "{answer}");
    assert!(answer.contains("not a decision"), "{answer}");
    let view = rig.view();
    let [bundle] = view.bundles.as_slice() else {
        panic!("one bundle: {:?}", view.bundles);
    };
    assert_eq!(bundle.state, BundleStateView::Current);
    assert_eq!(bundle.refs.len(), 2);
    let items: Vec<_> = bundle.refs.iter().map(|line| line.item).collect();
    assert!(items.contains(&one.item) && items.contains(&two.item));

    // The second call is the next revision, which replaces the first.
    let (answer, _) = run(
        &tool,
        serde_json::json!({"action": "bundle", "contributions": [label(one.contribution)]}),
    )
    .await
    .expect("a result");
    assert!(answer.starts_with("Posted bundle r2 as entry "), "{answer}");
    assert!(matches!(
        rig.view().bundles[0].state,
        BundleStateView::Replaced { revision: 2, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_call_that_names_nothing_real_is_refused_and_writes_nothing() {
    let report = Hash32::of(b"the report").to_hex();
    let rig = rig_with(6, b"the report".to_vec());
    contributed_as(&rig, "Write it", "report", &report).await;
    let tool = WorkTool::new();
    assert!(tool.bind_host(Arc::clone(&rig.host)));

    for input in [
        serde_json::json!({"action": "bundle"}),
        serde_json::json!({"action": "bundle", "contributions": []}),
        serde_json::json!({"action": "bundle", "contributions": ["Cffff0"]}),
        serde_json::json!({"action": "bundle", "contributions": ["write it"]}),
    ] {
        let (answer, is_error) = run(&tool, input.clone()).await.expect("a result");
        assert!(is_error, "{input}: {answer}");
        assert!(answer.starts_with("Not done: "), "{answer}");
    }
    assert!(
        matches!(
            run(
                &tool,
                serde_json::json!({"action": "bundle", "contributions": "C1234"})
            )
            .await,
            Err(ToolError::InvalidInput(_))
        ),
        "a list of labels, not one string"
    );
    assert!(rig.view().bundles.is_empty());
}
