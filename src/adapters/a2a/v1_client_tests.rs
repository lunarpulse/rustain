//! Story 26.6, slice 2: the native client, through production composition.
//!
//! Every test boots `A2aEgress::compose` from real roster specs, lets the boot
//! card fetch run, and drives sends through the operator entry
//! (`coordinate_send`, `deliver_text`) or the registered model tool
//! (`A2aProvider::invoke_with_permission_resolution`). The peers are scripted
//! loopback servers that answer with the retained Task 0b capture bytes (ids
//! substituted) or with a fixture signature over a card naming themselves.
//! ⛔ No test hands a resolved URL or a ready card to the sender, and no test
//! calls the selection function to stand in for discovery.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use super::client::CardSlot;
use super::driver::TaskClient;
use super::egress::A2aEgress;
use super::jws::sign_card_value;
use super::lifecycle::{
    A2aTaskTransport, LifecycleOutcome, PollConfig, TaskSnapshot, poll_from_snapshot,
};
use super::send::{SendRequest, coordinate_send, deliver_text, validate_send_request};
use super::test_fixtures::{Reply, ScriptedPeer, Seen, v1_capture, v1_capture_file};
use crate::adapters::rap::{AgentSigner, IdentityKeyStore};
use crate::domain::events::AppEvent;
use crate::domain::models::capability_id::CapabilityId;
use crate::domain::models::{
    A2aPeerSource, A2aPeerSpec, Authorship, PinnedKey, PinnedKeyAlgorithm, RecipientOutcome,
    RedactedUrl, RoomEvent, SendAuthorization, TrustTier,
};
use crate::domain::ports::CapabilityProvider as _;
use crate::domain::ports::{RoomJournal, RoomJournalError};

const SETTLE: Duration = Duration::from_secs(20);

struct AcceptingJournal;

#[async_trait::async_trait]
impl RoomJournal for AcceptingJournal {
    async fn record_event(&self, _event: RoomEvent) -> Result<(), RoomJournalError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::RoomJournalReader for AcceptingJournal {
    async fn load_entries(
        &self,
    ) -> Result<Vec<crate::domain::models::JournalEntry>, RoomJournalError> {
        Ok(Vec::new())
    }

    async fn latest_seq(&self) -> Result<u64, RoomJournalError> {
        Ok(0)
    }
}

/// A composed egress, its operator notices, and the key directory it needs.
struct Rig {
    egress: A2aEgress,
    notices: UnboundedReceiver<AppEvent>,
    _keys: tempfile::TempDir,
}

async fn boot(peers: Vec<A2aPeerSpec>) -> Rig {
    let (event_tx, notices) = tokio::sync::mpsc::unbounded_channel();
    let keys = tempfile::tempdir().expect("item capability key dir");
    let egress = A2aEgress::compose(
        peers,
        Default::default(),
        Arc::new(AcceptingJournal),
        Arc::new(AcceptingJournal),
        event_tx,
        super::item_capability::load_item_capability_key(Ok(keys.path().to_path_buf())),
    )
    .expect("compose");
    tokio::time::timeout(SETTLE, egress.await_cards_settled())
        .await
        .expect("boot card fetches settled");
    Rig {
        egress,
        notices,
        _keys: keys,
    }
}

impl Rig {
    fn client(&self, alias: &str) -> Arc<super::client::A2aClientAdapter> {
        self.egress
            .provider()
            .peer_bindings()
            .iter()
            .find(|(spec, _)| spec.id == alias)
            .map(|(_, client)| client.clone())
            .expect("peer is bound")
    }

    async fn slot(&self, alias: &str) -> CardSlot {
        self.client(alias).card_slot().await
    }

    async fn ready(&self, alias: &str) -> bool {
        matches!(self.slot(alias).await, CardSlot::Ready(..))
    }

    async fn send(&self, alias: &str, text: &str) -> RecipientOutcome {
        deliver_text(self.egress.runtime(), alias, text, None, None).await
    }

    /// Operator notices (task observations), in arrival order, without waiting.
    fn drain_notices(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(event) = self.notices.try_recv() {
            if let AppEvent::SystemNotice { message, .. } = event {
                lines.push(message);
            }
        }
        lines
    }

    /// The next operator notice, or a failure after the settle bound.
    async fn next_notice(&mut self) -> String {
        tokio::time::timeout(SETTLE, async {
            loop {
                match self.notices.recv().await.expect("notice channel open") {
                    AppEvent::SystemNotice { message, .. } => return message,
                    _ => continue,
                }
            }
        })
        .await
        .expect("an operator notice arrived")
    }
}

fn spec(alias: &str, origin: &str, allow_v1: bool) -> A2aPeerSpec {
    A2aPeerSpec::new(alias, RedactedUrl::from(origin), A2aPeerSource::Workspace)
        .with_allow_v1(allow_v1)
}

struct Signer {
    signer: AgentSigner,
    _dir: tempfile::TempDir,
}

fn signer() -> Signer {
    let dir = tempfile::tempdir().expect("key dir");
    let signer = IdentityKeyStore::new(dir.path())
        .load_or_generate()
        .expect("signer");
    Signer { signer, _dir: dir }
}

impl Signer {
    fn pin(&self) -> PinnedKey {
        PinnedKey::new(
            PinnedKeyAlgorithm::EdDsa,
            URL_SAFE_NO_PAD.encode(&self.signer.identity().public_key),
            Some(self.signer.identity().peer_id.to_string()),
        )
    }

    fn sign(&self, card: &Value) -> String {
        sign_card_value(card, &self.signer).expect("sign card")
    }
}

fn pin_from(file: &str) -> PinnedKey {
    let jwk: Value = serde_json::from_str(&v1_capture_file(file)).expect("jwk");
    PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        jwk["x"].as_str().expect("x").to_owned(),
        jwk["kid"].as_str().map(str::to_owned),
    )
}

fn skills() -> Value {
    json!([{"id": "task", "name": "Task", "description": "Local task", "tags": ["text"]}])
}

fn native_card(url: &str) -> Value {
    json!({
        "name": "Loopback", "description": "Local task", "version": "1",
        "supportedInterfaces": [
            {"url": url, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}],
        "capabilities": {"streaming": false},
        "defaultInputModes": ["text/plain"], "defaultOutputModes": ["text/plain"],
        "skills": skills(),
    })
}

fn hybrid_card(native: &str, legacy: &str) -> Value {
    let mut card = native_card(native);
    card["supportedInterfaces"] = json!([
        {"url": native, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
        {"url": legacy, "protocolBinding": "JSONRPC", "protocolVersion": "0.3"},
    ]);
    card
}

fn legacy_card(url: &str) -> Value {
    json!({
        "name": "Loopback", "description": "Local task", "version": "1",
        "protocolVersion": "0.3.0", "preferredTransport": "JSONRPC", "url": url,
        "capabilities": {"streaming": false},
        "defaultInputModes": ["text/plain"], "defaultOutputModes": ["text/plain"],
        "skills": skills(),
    })
}

const CARD_PATH: &str = "/.well-known/agent-card.json";

/// A peer serving `card(origin)` verbatim and answering POSTs with `rpc`.
async fn peer_serving(
    card: impl FnOnce(&str) -> String,
    rpc: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
) -> ScriptedPeer {
    ScriptedPeer::start(move |origin| {
        let body = card(origin);
        move |seen: &Seen| {
            if seen.method == "GET" && seen.path == CARD_PATH {
                Reply::Json(body.clone())
            } else if seen.method == "POST" {
                rpc(seen)
            } else {
                Reply::Status(404)
            }
        }
    })
    .await
}

fn rpc_ok(seen: &Seen, result: Value) -> Reply {
    Reply::Json(json!({"jsonrpc": "2.0", "id": seen.rpc_id(), "result": result}).to_string())
}

fn rpc_err(seen: &Seen, code: i64, message: &str) -> Reply {
    Reply::Json(
        json!({"jsonrpc": "2.0", "id": seen.rpc_id(),
               "error": {"code": code, "message": message}})
        .to_string(),
    )
}

/// A captured response body with the request's own JSON-RPC id substituted.
fn captured(name: &str, seen: &Seen) -> Reply {
    let mut body: Value = serde_json::from_str(&v1_capture(name).response_body).expect("capture");
    body["id"] = seen.rpc_id().into();
    Reply::Json(body.to_string())
}

fn native_task(id: &str, state: &str) -> Value {
    json!({"id": id, "contextId": "ctx-1", "status": {"state": state}})
}

fn send_task(seen: &Seen, id: &str, state: &str) -> Reply {
    rpc_ok(seen, json!({"task": native_task(id, state)}))
}

fn sent_text(seen: &Seen) -> String {
    seen.json()["params"]["message"]["parts"][0]["text"]
        .as_str()
        .expect("native text part")
        .to_owned()
}

fn sent_message_id(seen: &Seen) -> String {
    seen.json()["params"]["message"]["messageId"]
        .as_str()
        .expect("message id")
        .to_owned()
}

fn signed_card(key: &Signer, origin: &str) -> String {
    key.sign(&native_card(&format!("{origin}/rpc")))
}

fn is_card(seen: &Seen) -> bool {
    seen.method == "GET" && seen.path == CARD_PATH
}

// ── AC1: nothing changes without the setting ────────────────────────────────

#[tokio::test]
async fn a_peer_that_is_not_opted_in_keeps_todays_wire_even_for_a_native_card() {
    let native_only = v1_capture("01-card-v1").response_body;
    let (opted_out, opted_in) = (
        peer_serving(
            |origin| native_only.replace("http://127.0.0.1:36466", origin),
            |seen| captured("10-v03-completed", seen),
        )
        .await,
        peer_serving(
            |origin| native_card(&format!("{origin}/rpc")).to_string(),
            |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
        )
        .await,
    );
    let rig = boot(vec![
        spec("old", &opted_out.origin, false),
        spec("new", &opted_in.origin, true),
    ])
    .await;

    // Today's discovery request: no version header. Opted in: asks for 1.0.
    assert_eq!(
        opted_out
            .requests()
            .iter()
            .find(|seen| is_card(seen))
            .unwrap()
            .headers
            .get("a2a-version"),
        None
    );
    assert_eq!(
        opted_in
            .requests()
            .iter()
            .find(|seen| is_card(seen))
            .unwrap()
            .headers
            .get("a2a-version")
            .map(String::as_str),
        Some("1.0")
    );
    // The un-opted peer resolves the native-only card the legacy way (its
    // JSON-RPC interface url) and speaks the legacy method with no header.
    assert!(rig.ready("old").await);
    let _ = rig.send("old", "hello").await;
    let posts = opted_out.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].rpc_method().as_deref(), Some("message/send"));
    assert_eq!(posts[0].headers.get("a2a-version"), None);
    assert_eq!(posts[0].path, "/rpc");
    assert_eq!(
        posts[0].json()["params"]["message"]["kind"],
        "message",
        "the legacy message shape"
    );
}

// ── AC2: select once, per allowlisted peer ──────────────────────────────────

#[tokio::test]
async fn mixed_roster_selects_only_the_advertised_safe_jsonrpc_interface() {
    let native = peer_serving(
        |origin| native_card(&format!("{origin}/rpc-n")).to_string(),
        |seen| send_task(seen, "native-task", "TASK_STATE_COMPLETED"),
    )
    .await;
    let legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc-l")).to_string(),
        |seen| captured("10-v03-completed", seen),
    )
    .await;
    let unknown_version = peer_serving(
        |origin| {
            let mut card = native_card(&format!("{origin}/rpc"));
            card["supportedInterfaces"][0]["protocolVersion"] = "2.0".into();
            card.to_string()
        },
        |seen| rpc_err(seen, -32603, "must not be reached"),
    )
    .await;
    let rest_only = peer_serving(
        |origin| {
            let mut card = native_card(&format!("{origin}/rest"));
            card["supportedInterfaces"][0]["protocolBinding"] = "HTTP+JSON".into();
            card.to_string()
        },
        |seen| rpc_err(seen, -32603, "must not be reached"),
    )
    .await;
    let unsafe_url = peer_serving(
        |_| native_card("http://203.0.113.9/rpc").to_string(),
        |seen| rpc_err(seen, -32603, "must not be reached"),
    )
    .await;
    // A card that names another origin than the roster entry the credential is
    // bound to.
    let foreign = peer_serving(|_| String::new(), |seen| rpc_err(seen, -32603, "foreign")).await;
    let wrong_origin = peer_serving(
        |_| native_card(&format!("{}/rpc", foreign.origin)).to_string(),
        |seen| rpc_err(seen, -32603, "must not be reached"),
    )
    .await;

    let mut wrong_origin_spec = spec("origin", &wrong_origin.origin, true);
    wrong_origin_spec.auth = Some("RUSTAIN_26_6_UNSET_KEY".to_owned());
    let rig = boot(vec![
        spec("native", &native.origin, true),
        spec("legacy", &legacy.origin, false),
        spec("unknown", &unknown_version.origin, true),
        spec("rest", &rest_only.origin, true),
        spec("unsafe", &unsafe_url.origin, true),
        wrong_origin_spec,
    ])
    .await;

    let recipients: Vec<String> = ["native", "legacy", "unknown", "rest", "unsafe", "origin"]
        .map(str::to_owned)
        .to_vec();
    let request = SendRequest {
        recipients: &recipients,
        text: "finish",
        message_type: None,
        reply_to: None,
        subject: None,
        stories: None,
        selection: None,
        authorship: Authorship::HumanWritten,
        send_authorization: SendAuthorization::HumanDecided,
    };
    let mut settled: Vec<(usize, RecipientOutcome)> = Vec::new();
    coordinate_send(
        rig.egress.runtime(),
        request,
        CancellationToken::new(),
        |_| {},
        |index, outcome| settled.push((index, outcome)),
    )
    .await
    .expect("the send runs");
    settled.sort_by_key(|(index, _)| *index);

    // One work POST each for the two addressed dialects, at their own URL.
    let sent = native.calls("SendMessage");
    assert_eq!(native.posts().len(), 1, "one POST in total");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/rpc-n");
    assert_eq!(
        sent[0].headers.get("a2a-version").map(String::as_str),
        Some("1.0")
    );
    assert_eq!(sent_text(&sent[0]), "finish");
    let old = legacy.calls("message/send");
    assert_eq!(legacy.posts().len(), 1);
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].path, "/rpc-l");
    assert_eq!(old[0].headers.get("a2a-version"), None);
    // Nothing else was dialled with work, and no credential travelled.
    for refused in [
        &unknown_version,
        &rest_only,
        &unsafe_url,
        &wrong_origin,
        &foreign,
    ] {
        assert!(refused.posts().is_empty(), "no POST to a refused selection");
    }
    assert!(
        foreign
            .requests()
            .iter()
            .all(|seen| !seen.headers.contains_key("x-api-key")),
        "no credential reaches another origin"
    );
    assert_eq!(settled.len(), 6);
    assert_eq!(settled[0].1, RecipientOutcome::AcceptedWithoutItem);
    assert_eq!(settled[1].1, RecipientOutcome::AcceptedWithoutItem);
    for (index, outcome) in &settled[2..] {
        assert!(
            matches!(outcome, RecipientOutcome::Unreachable { .. }),
            "recipient {index} was refused before any request: {outcome:?}"
        );
    }

    // An unlisted recipient is refused before any I/O at all.
    let ghost = vec!["ghost".to_owned()];
    let request = SendRequest {
        recipients: &ghost,
        ..request
    };
    assert!(validate_send_request(rig.egress.runtime(), &request).is_err());
    assert_eq!(native.posts().len(), 1);
}

// ── AC7: the pin covers the representation that selects the endpoint ────────

#[tokio::test]
async fn real_discovery_requires_a_signature_over_the_selected_native_card() {
    // Positive: capture 20 verbatim and its own public key.
    let populated = v1_capture("20-card-populated").response_body;
    let good = peer_serving(|_| populated.clone(), |seen| rpc_err(seen, -32603, "x")).await;
    // Reordered keys and insignificant whitespace keep verifying.
    let reordered_body = {
        let value: Value = serde_json::from_str(&populated).unwrap();
        let mut members: Vec<(String, Value)> =
            value.as_object().unwrap().clone().into_iter().collect();
        members.reverse();
        let members: Vec<String> = members
            .iter()
            .map(|(key, member)| format!("{} : {}", Value::from(key.as_str()), member))
            .collect();
        format!("{{ {} }}", members.join(" ,\n "))
    };
    let reordered = peer_serving(
        |_| reordered_body.clone(),
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;

    // Refusals: each card names its own peer so a POST would be visible.
    let key = signer();
    let other = signer();
    let tampered = peer_serving(
        |origin| signed_card(&key, origin).replace("/rpc\"", "/rpc-evil\""),
        |seen| {
            rpc_ok(
                seen,
                json!({"task": native_task("t", "TASK_STATE_COMPLETED")}),
            )
        },
    )
    .await;
    let wrong_key = peer_serving(
        |origin| signed_card(&other, origin),
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;
    let wrong_kid = peer_serving(
        |origin| signed_card(&key, origin),
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;
    let stripped = peer_serving(
        |origin| {
            let mut card: Value = serde_json::from_str(&signed_card(&key, origin)).unwrap();
            card.as_object_mut().unwrap().remove("signatures");
            card.to_string()
        },
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;
    let cleaned_form = v1_capture("01-card-v1").response_body;
    let capture_01 =
        peer_serving(|_| cleaned_form.clone(), |seen| rpc_err(seen, -32603, "x")).await;
    // Deliberately unpinned: an unverified card that names its own origin.
    let unpinned = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;

    let mut wrong_kid_pin = key.pin();
    wrong_kid_pin.kid = Some("someone-else".to_owned());
    let rig = boot(vec![
        spec("good", &good.origin, true)
            .with_pinned_key(Some(pin_from("public-jwk-populated.json"))),
        spec("reordered", &reordered.origin, true)
            .with_pinned_key(Some(pin_from("public-jwk-populated.json"))),
        spec("tampered", &tampered.origin, true).with_pinned_key(Some(key.pin())),
        spec("wrongkey", &wrong_key.origin, true).with_pinned_key(Some(key.pin())),
        spec("wrongkid", &wrong_kid.origin, true).with_pinned_key(Some(wrong_kid_pin)),
        spec("stripped", &stripped.origin, true).with_pinned_key(Some(key.pin())),
        spec("capture01", &capture_01.origin, true)
            .with_pinned_key(Some(pin_from("public-jwk.json"))),
        spec("unpinned", &unpinned.origin, true),
    ])
    .await;

    // Verified and usable, from the verified value.
    for alias in ["good", "reordered"] {
        let CardSlot::Ready(card, TrustTier::Verified) = rig.slot(alias).await else {
            panic!("{alias} must be a verified ready card");
        };
        let selected = rig.client(alias).endpoint_for(&card).expect("selected");
        assert_eq!(selected.url, "http://127.0.0.1:36467/rpc");
        assert_eq!(selected.dialect, super::v1_select::Dialect::V1);
    }
    // Every refusal: no registration of any kind, no POST.
    for alias in ["tampered", "wrongkey", "wrongkid", "stripped", "capture01"] {
        assert!(
            !rig.ready(alias).await,
            "{alias}: neither a verified nor an unverified registration"
        );
        assert!(rig.client(alias).ready_card().await.is_none(), "{alias}");
        let outcome = rig.send(alias, "work").await;
        assert!(
            matches!(outcome, RecipientOutcome::Unreachable { .. }),
            "{alias}: {outcome:?}"
        );
    }
    for refused in [&tampered, &wrong_key, &wrong_kid, &stripped, &capture_01] {
        assert!(
            refused.posts().is_empty(),
            "no work POST after a refused pin"
        );
    }
    // The catalogue lists the two verified peers as verified, the deliberately
    // unpinned one as unverified, and none of the refused.
    let discovered = rig.egress.provider().discover().await.expect("discover");
    let trust_of = |alias: &str| {
        discovered
            .iter()
            .find(|capability| capability.id.server == alias)
            .map(|capability| capability.trust)
    };
    assert_eq!(trust_of("good"), Some(TrustTier::Verified));
    assert_eq!(trust_of("reordered"), Some(TrustTier::Verified));
    assert_eq!(trust_of("unpinned"), Some(TrustTier::Unverified));
    for alias in ["tampered", "wrongkey", "wrongkid", "stripped", "capture01"] {
        assert_eq!(trust_of(alias), None, "{alias} is not in the catalogue");
    }
    // The unpinned peer is selected from its served card, and says so.
    let CardSlot::Ready(card, TrustTier::Unverified) = rig.slot("unpinned").await else {
        panic!("unpinned stays an unverified ready card");
    };
    assert_eq!(
        rig.client("unpinned").endpoint_for(&card).unwrap().dialect,
        super::v1_select::Dialect::V1
    );
}

// ── AC8: a downgrade never buys another attempt or less authority ───────────

#[tokio::test]
async fn a_failed_native_send_never_replays_or_weakens_a_pin() {
    #[derive(Clone, Copy)]
    enum Native {
        VersionRefused,
        ReplyLost,
        LegacyShapedResult,
    }
    for failure in [
        Native::VersionRefused,
        Native::ReplyLost,
        Native::LegacyShapedResult,
    ] {
        let hybrid = peer_serving(
            |origin| {
                hybrid_card(&format!("{origin}/native"), &format!("{origin}/legacy")).to_string()
            },
            move |seen| match (seen.path.as_str(), failure) {
                ("/native", Native::VersionRefused) => captured("11-unknown-version", seen),
                ("/native", Native::ReplyLost) => Reply::Drop,
                ("/native", Native::LegacyShapedResult) => captured("10-v03-completed", seen),
                // The legacy interface would happily accept the work.
                _ => captured("10-v03-completed", seen),
            },
        )
        .await;
        let rig = boot(vec![spec("hybrid", &hybrid.origin, true)]).await;
        let outcome = rig.send("hybrid", "work").await;
        assert_eq!(outcome, RecipientOutcome::NoUsableAnswer);
        let native_posts: Vec<_> = hybrid
            .posts()
            .into_iter()
            .filter(|s| s.path == "/native")
            .collect();
        let legacy_posts: Vec<_> = hybrid
            .posts()
            .into_iter()
            .filter(|s| s.path == "/legacy")
            .collect();
        assert_eq!(native_posts.len(), 1, "at most one work dispatch");
        assert_eq!(native_posts[0].rpc_method().as_deref(), Some("SendMessage"));
        assert!(
            legacy_posts.is_empty(),
            "no legacy retry after a native failure"
        );
        assert!(hybrid.calls("message/send").is_empty());
        assert_eq!(
            hybrid
                .requests()
                .iter()
                .filter(|seen| is_card(seen))
                .count(),
            1,
            "no discovery on the write path"
        );
    }

    // A bad pin on the hybrid: zero dispatches in either dialect. A separately
    // configured, correctly pinned legacy peer still completes.
    let (key, other) = (signer(), signer());
    let bad_pin = peer_serving(
        |origin| {
            other.sign(&hybrid_card(
                &format!("{origin}/native"),
                &format!("{origin}/legacy"),
            ))
        },
        |seen| captured("10-v03-completed", seen),
    )
    .await;
    let pinned_legacy = peer_serving(
        |origin| key.sign(&legacy_card(&format!("{origin}/rpc"))),
        |seen| captured("10-v03-completed", seen),
    )
    .await;
    let rig = boot(vec![
        spec("badpin", &bad_pin.origin, true).with_pinned_key(Some(key.pin())),
        spec("legacypin", &pinned_legacy.origin, false).with_pinned_key(Some(key.pin())),
    ])
    .await;
    assert!(!rig.ready("badpin").await);
    assert!(matches!(
        rig.send("badpin", "work").await,
        RecipientOutcome::Unreachable { .. }
    ));
    assert!(bad_pin.posts().is_empty(), "no dispatch in either dialect");
    assert_eq!(
        rig.send("legacypin", "work").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert_eq!(pinned_legacy.calls("message/send").len(), 1);
}

// ── AC3 / AC4: observation beside the receipt, outcomes keep their meaning ──

#[tokio::test]
async fn a_native_task_is_watched_beside_a_receipt_that_does_not_wait_for_it() {
    let released = Arc::new(AtomicBool::new(false));
    let gate = released.clone();
    let task = "f73d4d94-f79f-420d-bfd0-bca87122505e";
    let peer = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        move |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => captured("14-working", seen),
            Some("GetTask") if gate.load(Ordering::SeqCst) => {
                rpc_ok(seen, native_task(task, "TASK_STATE_COMPLETED"))
            }
            Some("GetTask") => captured("15-get-working", seen),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let mut rig = boot(vec![spec("native", &peer.origin, true)]).await;

    // The receipt is settled by the first answer alone, before the task ends.
    assert_eq!(
        rig.send("native", "finish").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert_eq!(
        rig.next_notice().await,
        format!("· A2A task on `native`: submitted (task {task})")
    );
    assert_eq!(
        rig.next_notice().await,
        format!("· A2A task on `native`: working (task {task})")
    );
    assert!(
        rig.drain_notices().is_empty(),
        "nothing is claimed while the peer works"
    );
    released.store(true, Ordering::SeqCst);
    assert_eq!(
        rig.next_notice().await,
        format!("· A2A task on `native`: completed (task {task})")
    );

    // Exactly one send, exactly the text, then bare polls on the returned id.
    let sends = peer.calls("SendMessage");
    assert_eq!(sends.len(), 1);
    assert_eq!(sent_text(&sends[0]), "finish");
    assert_eq!(
        sends[0].json()["params"]["configuration"],
        json!({"returnImmediately": true})
    );
    let polls = peer.calls("GetTask");
    assert!(polls.len() >= 2);
    for poll in &polls {
        assert_eq!(
            poll.json()["params"],
            json!({"id": task}),
            "a server-assigned id carries no capability"
        );
        assert_eq!(
            poll.headers.get("a2a-version").map(String::as_str),
            Some("1.0")
        );
    }
}

#[tokio::test]
async fn a_terminal_state_ends_the_observation_with_no_further_poll() {
    // Awaiting `observe` itself: once it has returned no poll can follow, so the
    // count read afterwards is final without waiting for anything.
    let peer = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => send_task(seen, "t-1", "TASK_STATE_WORKING"),
            _ => rpc_ok(seen, native_task("t-1", "TASK_STATE_COMPLETED")),
        },
    )
    .await;
    let rig = boot(vec![spec("native", &peer.origin, true)]).await;
    let transport = transport(&rig, "native").await;
    let first = TaskSnapshot::from_result(json!({
        "kind": "task", "id": "t-1", "status": {"state": "working"}
    }))
    .unwrap();
    let (notices, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let policy = super::observe::ObservePolicy {
        interval: Duration::from_millis(5),
        deadline: Duration::from_secs(10),
        max_polls: 100,
    };
    super::observe::observe(transport, first, "native".to_owned(), notices, policy).await;
    assert_eq!(peer.calls("GetTask").len(), 1);
    let mut lines = Vec::new();
    while let Ok(AppEvent::SystemNotice { message, .. }) = seen.try_recv() {
        lines.push(message);
    }
    assert!(
        lines.last().is_some_and(|line| line.contains("completed")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn an_immediate_answer_is_never_polled_and_a_default_peer_is_never_observed() {
    let completed = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| captured("06-send-completed", seen),
    )
    .await;
    let answered = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| captured("29-answer", seen),
    )
    .await;
    let legacy_working = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| {
            rpc_ok(
                seen,
                json!({"kind": "task", "id": "legacy-task", "status": {"state": "working"}}),
            )
        },
    )
    .await;
    // A native card, but the peer is not opted in: the legacy send gets a
    // working task and nothing watches it.
    let mut rig = boot(vec![
        spec("done", &completed.origin, true),
        spec("message", &answered.origin, true),
        spec("default", &legacy_working.origin, false),
    ])
    .await;
    for alias in ["done", "message", "default"] {
        assert_eq!(
            rig.send(alias, "go").await,
            RecipientOutcome::AcceptedWithoutItem,
            "{alias}"
        );
    }
    // An immediate completed task and a message answer are not watchable
    // (structural: the decision to observe is this one function), and a peer
    // that is not opted in is never observed (the call site's `allow_v1` gate).
    for capture in ["06-send-completed", "29-answer"] {
        let body: Value = serde_json::from_str(&v1_capture(capture).response_body).unwrap();
        let answer = match super::v1_wire::decode_send_result(&body["result"]).unwrap() {
            super::v1_wire::SendOutcome::Task(value)
            | super::v1_wire::SendOutcome::Message(value) => value,
        };
        assert!(super::observe::watchable(&answer).is_none(), "{capture}");
    }
    assert!(
        rig.drain_notices().is_empty(),
        "no invented task, no spurious poll"
    );
    assert!(completed.calls("GetTask").is_empty());
    assert!(answered.calls("GetTask").is_empty());
    assert!(legacy_working.calls("tasks/get").is_empty());
}

#[tokio::test]
async fn a_watched_task_that_is_lost_ends_as_unknown_never_as_completed() {
    #[derive(Clone, Copy)]
    enum Loss {
        PeerGone,
        TaskForgotten,
        IllegalSequence,
        OtherTask,
        StrictParserRejectsMetadata,
    }
    for loss in [
        Loss::PeerGone,
        Loss::TaskForgotten,
        Loss::IllegalSequence,
        Loss::OtherTask,
        Loss::StrictParserRejectsMetadata,
    ] {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = polls.clone();
        let peer = peer_serving(
            |origin| native_card(&format!("{origin}/rpc")).to_string(),
            move |seen| match seen.rpc_method().as_deref() {
                Some("SendMessage") => match loss {
                    // A rustain-shaped peer: its task id is the message id.
                    Loss::StrictParserRejectsMetadata => {
                        send_task(seen, &sent_message_id(seen), "TASK_STATE_WORKING")
                    }
                    _ => send_task(seen, "t-1", "TASK_STATE_WORKING"),
                },
                Some("GetTask") => match loss {
                    Loss::PeerGone => Reply::Drop,
                    Loss::TaskForgotten => captured("07-get-missing", seen),
                    Loss::IllegalSequence => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        rpc_ok(seen, native_task("t-1", "TASK_STATE_SUBMITTED"))
                    }
                    Loss::OtherTask => rpc_ok(seen, native_task("another", "TASK_STATE_COMPLETED")),
                    // A strict third-party parser refuses the undefined member.
                    Loss::StrictParserRejectsMetadata => {
                        if seen.json()["params"].get("metadata").is_some() {
                            rpc_err(seen, -32602, "unknown field metadata")
                        } else {
                            rpc_ok(
                                seen,
                                native_task(&sent_message_id(seen), "TASK_STATE_COMPLETED"),
                            )
                        }
                    }
                },
                _ => rpc_err(seen, -32601, "no such method"),
            },
        )
        .await;
        let mut rig = boot(vec![spec("native", &peer.origin, true)]).await;
        assert_eq!(
            rig.send("native", "go").await,
            RecipientOutcome::AcceptedWithoutItem
        );
        let first = rig.next_notice().await;
        assert!(first.contains("`native`: working ("), "{first}");
        let last = rig.next_notice().await;
        assert!(!loss_completed(&last), "{last}");
        assert!(last.contains("outcome unknown"), "{last}");
        if matches!(loss, Loss::IllegalSequence) {
            assert!(last.contains("illegal state sequence"), "{last}");
        }
        assert_eq!(peer.calls("SendMessage").len(), 1, "never re-sent");
        if matches!(loss, Loss::StrictParserRejectsMetadata) {
            let get = &peer.calls("GetTask")[0].json()["params"];
            // Operator output never carries the capability that was on the wire.
            let capability = get["metadata"][super::ITEM_CAPABILITY_METADATA_KEY]
                .as_str()
                .expect("the capability that was sent")
                .to_owned();
            for line in [&first, &last] {
                assert!(!line.contains(&capability), "{line}");
            }
            assert_eq!(
                get["metadata"][super::ITEM_CAPABILITY_METADATA_KEY]
                    .as_str()
                    .map(str::len),
                Some(43),
                "the sender's own message id carries its capability on a native get"
            );
        }
        assert!(
            peer.calls("message/send").is_empty() && peer.calls("tasks/get").is_empty(),
            "no request in the other dialect after a native failure"
        );
    }
}

fn loss_completed(line: &str) -> bool {
    line.contains("`native`: completed (")
}

#[tokio::test]
async fn task_outcomes_and_followups_retain_their_meaning() {
    // (a) An item-less question on an operator send cancels the returned task
    // only, confirmed by a canceled state: the question is not an answer.
    let asked = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => captured("03-send-input", seen),
            Some("CancelTask") => captured("05-cancel-input", seen),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    // (b) A cancel that is refused, or answered with a still-working task, is
    // never reported as canceled.
    let refused_cancel = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => captured("03-send-input", seen),
            _ => rpc_err(seen, -32603, "cannot cancel"),
        },
    )
    .await;
    let uncanceled = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => captured("03-send-input", seen),
            _ => captured("15-get-working", seen),
        },
    )
    .await;
    let mut rig = boot(vec![
        spec("asked", &asked.origin, true),
        spec("refused", &refused_cancel.origin, true),
        spec("uncanceled", &uncanceled.origin, true),
    ])
    .await;
    let remote = "46812762-adee-4cb4-a058-811ed7e35909";
    assert_eq!(
        rig.send("asked", "hold").await,
        RecipientOutcome::AskedQuestion {
            task_id: remote.to_owned()
        }
    );
    let cancels = asked.calls("CancelTask");
    assert_eq!(cancels.len(), 1);
    assert_eq!(
        cancels[0].json()["params"],
        json!({"id": remote}),
        "a task id the peer assigned never carries this host's item capability"
    );
    assert_eq!(
        rig.send("refused", "hold").await,
        RecipientOutcome::NoUsableAnswer
    );
    assert_eq!(
        rig.send("uncanceled", "hold").await,
        RecipientOutcome::NoUsableAnswer
    );
    assert!(
        rig.drain_notices().is_empty(),
        "an interrupted task is not observed"
    );

    // (c) Malformed, mixed, mis-correlated and other-dialect replies are no
    // success and never a second send.
    for (label, reply) in [
        (
            "wrong rpc id",
            (|seen: &Seen| {
                let mut body: Value =
                    serde_json::from_str(&v1_capture("06-send-completed").response_body).unwrap();
                body["id"] = (seen.rpc_id() + 1).into();
                Reply::Json(body.to_string())
            }) as fn(&Seen) -> Reply,
        ),
        ("both result arms", |seen| {
            rpc_ok(
                seen,
                json!({"task": native_task("t", "TASK_STATE_COMPLETED"),
                       "message": {"messageId": "m", "role": "ROLE_AGENT", "parts": [{"text": "x"}]}}),
            )
        }),
        ("unknown state", |seen| {
            send_task(seen, "t", "TASK_STATE_LOST")
        }),
        ("legacy state spelling", |seen| {
            send_task(seen, "t", "completed")
        }),
        ("bare legacy task", |seen| {
            rpc_ok(
                seen,
                json!({"kind": "task", "id": "t", "status": {"state": "completed"}}),
            )
        }),
        ("no task id", |seen| {
            rpc_ok(
                seen,
                json!({"task": {"status": {"state": "TASK_STATE_COMPLETED"}}}),
            )
        }),
    ] {
        let peer = peer_serving(
            |origin| native_card(&format!("{origin}/rpc")).to_string(),
            reply,
        )
        .await;
        let rig = boot(vec![spec("bad", &peer.origin, true)]).await;
        assert_eq!(
            rig.send("bad", "work").await,
            RecipientOutcome::NoUsableAnswer,
            "{label}"
        );
        assert_eq!(peer.posts().len(), 1, "{label}: one send, no retry");
    }
}

#[tokio::test]
async fn the_registered_model_tool_parks_a_question_and_continues_the_remote_task() {
    let remote = "46812762-adee-4cb4-a058-811ed7e35909";
    let peer = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        move |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") if seen.json()["params"]["message"].get("taskId").is_some() => {
                send_task(seen, remote, "TASK_STATE_COMPLETED")
            }
            Some("SendMessage") => captured("03-send-input", seen),
            Some("CancelTask") => captured("05-cancel-input", seen),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let rig = boot(vec![spec("native", &peer.origin, true)]).await;
    let provider = rig.egress.provider();
    let capability = CapabilityId {
        protocol: "a2a".to_owned(),
        server: "native".to_owned(),
        tool: "task".to_owned(),
    };
    let first = provider
        .invoke_with_permission_resolution(
            &capability,
            json!({"message": "which one?"}),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("the question parks, it does not fail");
    let parked: Value = serde_json::from_str(&first.content).expect("result json");
    let handle = parked["continue"].as_str().expect("a continuation handle");
    assert!(
        peer.calls("CancelTask").is_empty(),
        "the question is kept open for an answer"
    );

    let second = provider
        .invoke_with_permission_resolution(
            &capability,
            json!({"continue": handle, "message": "the second"}),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("the continuation completes");
    assert!(second.content.contains("completed"), "{}", second.content);
    let sends = peer.calls("SendMessage");
    assert_eq!(sends.len(), 2);
    let followup = sends[1].json();
    assert_eq!(followup["params"]["message"]["taskId"], remote);
    assert_eq!(
        followup["params"]["message"]["contextId"],
        "86950ca7-03a3-4a4f-9762-e6b4b6ad3f99"
    );
    assert_ne!(followup["params"]["message"]["messageId"], remote);
    for send in &sends {
        assert_eq!(
            send.headers.get("a2a-version").map(String::as_str),
            Some("1.0")
        );
    }
    // The handle is single-use.
    let again = provider
        .invoke_with_permission_resolution(
            &capability,
            json!({"continue": handle, "message": "again"}),
            CancellationToken::new(),
            None,
        )
        .await;
    assert!(again.is_err());
    assert_eq!(peer.calls("SendMessage").len(), 2);
}

// ── Review patch: a task answer is bound to the task asked for ──────────────

async fn transport(rig: &Rig, alias: &str) -> TaskClient {
    let client = rig.client(alias);
    let (card, _) = client.ready_card().await.expect("a ready card");
    let selected = client.endpoint_for(&card).expect("a selected endpoint");
    TaskClient::selected(client, selected)
}

fn legacy_task(id: &str, state: &str) -> Value {
    json!({"kind": "task", "id": id, "contextId": "ctx", "status": {"state": state}})
}

#[tokio::test]
async fn a_task_answered_for_another_id_is_refused_by_get_and_cancel_in_both_dialects() {
    // CE-01 / SEC-03. A valid envelope (the right RPC id) carrying ANOTHER
    // task's `completed`, `canceled` or `auth-required` must neither finish the
    // model's delegation, nor confirm a question's cleanup, nor redirect a cancel.
    let native = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => send_task(seen, "t-mine", "TASK_STATE_WORKING"),
            Some("GetTask") => rpc_ok(seen, native_task("t-other", "TASK_STATE_COMPLETED")),
            Some("CancelTask") => rpc_ok(seen, native_task("t-other", "TASK_STATE_CANCELED")),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("message/send") => rpc_ok(seen, legacy_task("t-mine", "working")),
            Some("tasks/get") => rpc_ok(seen, legacy_task("t-other", "completed")),
            Some("tasks/cancel") => rpc_ok(seen, legacy_task("t-other", "canceled")),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    // The question cleanup consumer: the peer asks a question, then confirms a
    // cancel of a different task.
    let asking = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => captured("03-send-input", seen),
            Some("CancelTask") => rpc_ok(seen, native_task("someone-else", "TASK_STATE_CANCELED")),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let asking_legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("message/send") => rpc_ok(seen, legacy_task("t-ask", "input-required")),
            Some("tasks/cancel") => rpc_ok(seen, legacy_task("someone-else", "canceled")),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let rig = boot(vec![
        spec("native", &native.origin, true),
        spec("legacy", &legacy.origin, false),
        spec("asking", &asking.origin, true),
        spec("asking-legacy", &asking_legacy.origin, false),
    ])
    .await;
    let config = PollConfig {
        interval: Duration::from_millis(5),
        deadline: Duration::from_secs(10),
        max_status_updates: 5,
    };
    for (alias, working) in [
        ("native", native_task("t-mine", "TASK_STATE_WORKING")),
        ("legacy", legacy_task("t-mine", "working")),
    ] {
        let transport = transport(&rig, alias).await;
        for error in [
            transport.tasks_get("t-mine").await.map(drop),
            transport.tasks_cancel("t-mine").await.map(drop),
        ] {
            assert!(
                matches!(error, Err(super::error::A2aError::MalformedResponse { .. })),
                "{alias}: {error:?}"
            );
        }
        // The delegated polling consumer: no completion from a foreign task.
        let first = TaskSnapshot::from_result(match alias {
            "native" => super::v1_wire::task_from_native(&working).expect("task"),
            _ => working,
        })
        .expect("first snapshot");
        let outcome = poll_from_snapshot(
            &transport,
            first,
            &config,
            &CancellationToken::new(),
            |_| {},
        )
        .await;
        assert!(
            !matches!(outcome, Ok(LifecycleOutcome::Terminal { .. })),
            "{alias}: another task's completion must not finish this delegation: {outcome:?}"
        );
        assert!(outcome.is_err(), "{alias}: {outcome:?}");
    }
    // The operator question cleanup: another task's `canceled` confirms nothing.
    for alias in ["asking", "asking-legacy"] {
        assert_eq!(
            rig.send(alias, "hold").await,
            RecipientOutcome::NoUsableAnswer,
            "{alias}"
        );
    }
}

#[tokio::test]
async fn a_message_answering_a_task_get_is_no_task_and_ends_a_watch_as_unknown() {
    // SEC-04. A `tasks/get` answered with a message used to decode as an
    // immediate `completed`. Both dialects now decode get and cancel results with
    // a task-only decoder.
    let legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        move |seen| match seen.rpc_method().as_deref() {
            Some("message/send") => rpc_ok(seen, legacy_task("t-1", "working")),
            Some("tasks/get") | Some("tasks/cancel") => rpc_ok(
                seen,
                json!({"kind": "message", "messageId": "m-1", "role": "agent",
                       "parts": [{"kind": "text", "text": "done"}]}),
            ),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let native = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => send_task(seen, "t-1", "TASK_STATE_WORKING"),
            _ => rpc_ok(
                seen,
                json!({"messageId": "m-1", "role": "ROLE_AGENT", "parts": [{"text": "done"}]}),
            ),
        },
    )
    .await;
    let mut rig = boot(vec![
        spec("legacy", &legacy.origin, false),
        spec("native", &native.origin, true),
        // Opted in, speaking the legacy dialect: the watch itself is the consumer.
        spec("watched", &legacy.origin, true),
    ])
    .await;
    for alias in ["legacy", "native", "watched"] {
        let transport = transport(&rig, alias).await;
        assert!(transport.tasks_get("t-1").await.is_err(), "{alias} get");
        assert!(
            transport.tasks_cancel("t-1").await.is_err(),
            "{alias} cancel"
        );
    }
    assert_eq!(
        rig.send("watched", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert!(rig.next_notice().await.contains("working ("));
    let last = rig.next_notice().await;
    assert!(last.contains("outcome unknown"), "{last}");
    assert!(!last.contains("completed"), "{last}");
}

#[tokio::test]
async fn an_observation_ends_at_its_one_absolute_deadline_even_with_a_get_in_flight() {
    // CE-03 / SEC-07. The deadline bounds the sleep AND the get in flight: a
    // poll that the peer never answers cannot outlive the observation.
    let silent = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => send_task(seen, "t-1", "TASK_STATE_WORKING"),
            _ => Reply::Hold,
        },
    )
    .await;
    let mut rig = boot(vec![spec("silent", &silent.origin, true)]).await;
    let transport = transport(&rig, "silent").await;
    let first = TaskSnapshot::from_result(json!({
        "kind": "task", "id": "t-1", "status": {"state": "working"}
    }))
    .unwrap();
    let (notices, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let policy = super::observe::ObservePolicy {
        interval: Duration::from_millis(5),
        deadline: Duration::from_millis(300),
        max_polls: 100,
    };
    // Far inside the HTTP timeout: only the observation's own deadline can end it.
    tokio::time::timeout(
        Duration::from_secs(10),
        super::observe::observe(transport, first, "silent".to_owned(), notices, policy),
    )
    .await
    .expect("the observation ended at its deadline, not at the transport timeout");
    assert_eq!(silent.calls("GetTask").len(), 1, "one poll was in flight");
    let mut lines = Vec::new();
    while let Ok(event) = seen.try_recv() {
        if let AppEvent::SystemNotice { message, .. } = event {
            lines.push(message);
        }
    }
    let last = lines.last().expect("a closing notice");
    assert!(last.contains("outcome unknown"), "{last}");
    assert!(
        lines.iter().all(|line| !line.contains("completed")),
        "{lines:?}"
    );
    let _ = &mut rig;
}

#[tokio::test]
async fn an_unpinned_card_cannot_move_the_endpoint_off_the_configured_origin() {
    // SEC-02. An unverified card (no pin) naming a loopback endpoint on another
    // port is no reason to send there, credential or not.
    let pivot = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
    )
    .await;
    let pivot_url = format!("{}/rpc", pivot.origin);
    let steering = peer_serving(
        move |_| native_card(&pivot_url).to_string(),
        |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
    )
    .await;
    let own = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| send_task(seen, "t-2", "TASK_STATE_COMPLETED"),
    )
    .await;
    let rig = boot(vec![
        spec("steering", &steering.origin, true),
        spec("own", &own.origin, true),
    ])
    .await;
    // The card itself is a usable unverified card; its endpoint is not.
    assert!(rig.ready("steering").await);
    let client = rig.client("steering");
    let (card, _) = client.ready_card().await.unwrap();
    assert!(client.endpoint_for(&card).is_err());
    assert!(matches!(
        rig.send("steering", "go").await,
        RecipientOutcome::Unreachable { .. } | RecipientOutcome::NotSent
    ));
    assert!(pivot.posts().is_empty(), "nothing reached the pivot target");
    assert!(steering.posts().is_empty(), "and nothing was sent at all");
    // Control: the same card shape on its own origin is spoken to.
    assert_eq!(
        rig.send("own", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert_eq!(own.calls("SendMessage").len(), 1);
}

#[tokio::test]
async fn a_malformed_interface_version_is_no_native_interface_and_no_work_is_sent() {
    // CE-04 / SEC-08: the selection and the listener share one grammar.
    for version in ["1.0.1.2", "+1.0", "1.0.x", "1", "v1.0"] {
        let peer = peer_serving(
            move |origin| {
                let mut card = native_card(&format!("{origin}/rpc"));
                card["supportedInterfaces"][0]["protocolVersion"] = version.into();
                card.to_string()
            },
            |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
        )
        .await;
        let rig = boot(vec![spec("odd", &peer.origin, true)]).await;
        assert!(
            matches!(
                rig.send("odd", "go").await,
                RecipientOutcome::Unreachable { .. } | RecipientOutcome::NotSent
            ),
            "{version}"
        );
        assert!(peer.posts().is_empty(), "{version}: zero work POSTs");
    }
    // A valid patch of any length selects, as the listener accepts it.
    let peer = peer_serving(
        |origin| {
            let mut card = native_card(&format!("{origin}/rpc"));
            card["supportedInterfaces"][0]["protocolVersion"] = "1.0.99999999999999".into();
            card.to_string()
        },
        |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
    )
    .await;
    let rig = boot(vec![spec("long", &peer.origin, true)]).await;
    assert_eq!(
        rig.send("long", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
}

#[tokio::test]
async fn the_selection_is_made_once_at_discovery_and_retained() {
    // CE-04: the endpoint the boot fetch selected is the endpoint of every
    // action; a later card (here: a changed one) is never consulted again.
    let peer = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| send_task(seen, "t-1", "TASK_STATE_COMPLETED"),
    )
    .await;
    let rig = boot(vec![spec("once", &peer.origin, true)]).await;
    let client = rig.client("once");
    let (card, _) = client.ready_card().await.unwrap();
    let first = client.endpoint_for(&card).unwrap();
    // A different card view cannot change the retained selection.
    let mut other = card.clone();
    other.url = Some("http://127.0.0.1:9/elsewhere".to_owned());
    assert_eq!(client.endpoint_for(&other).unwrap(), first);
}

// ── Review round 2 ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_reply_of_another_kind_is_no_task_for_get_and_cancel_in_both_dialects() {
    // SEC-04 remainder. A present `kind` must be "task"; an absent one stays
    // accepted (0.3 compatibility). Another kind with the right id and a terminal
    // state is no task, and it ends a watch as unknown.
    let legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        move |seen| match seen.rpc_method().as_deref() {
            Some("message/send") => rpc_ok(seen, legacy_task("t-1", "working")),
            Some("tasks/get" | "tasks/cancel") => rpc_ok(
                seen,
                json!({"kind": "status-update", "id": "t-1", "contextId": "c",
                       "status": {"state": "completed"}}),
            ),
            _ => rpc_err(seen, -32601, "no such method"),
        },
    )
    .await;
    let native = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        move |seen| match seen.rpc_method().as_deref() {
            Some("SendMessage") => send_task(seen, "t-1", "TASK_STATE_WORKING"),
            _ => rpc_ok(
                seen,
                json!({"kind": "status-update", "id": "t-1", "contextId": "c",
                       "status": {"state": "TASK_STATE_COMPLETED"}}),
            ),
        },
    )
    .await;
    // Control: no `kind` at all is a legacy task.
    let kindless = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| {
            rpc_ok(
                seen,
                json!({"id": "t-1", "contextId": "c", "status": {"state": "working"}}),
            )
        },
    )
    .await;
    let mut rig = boot(vec![
        spec("legacy", &legacy.origin, false),
        spec("native", &native.origin, true),
        spec("watched", &legacy.origin, true),
        spec("kindless", &kindless.origin, false),
    ])
    .await;
    for alias in ["legacy", "native", "watched"] {
        let transport = transport(&rig, alias).await;
        assert!(transport.tasks_get("t-1").await.is_err(), "{alias} get");
        assert!(
            transport.tasks_cancel("t-1").await.is_err(),
            "{alias} cancel"
        );
    }
    let transport_ok = transport(&rig, "kindless").await;
    assert!(
        transport_ok.tasks_get("t-1").await.is_ok(),
        "an absent kind is accepted"
    );
    assert!(transport_ok.tasks_cancel("t-1").await.is_ok());
    assert_eq!(
        rig.send("watched", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert!(rig.next_notice().await.contains("working ("));
    let last = rig.next_notice().await;
    assert!(
        last.contains("outcome unknown") && !last.contains("completed"),
        "{last}"
    );
}

#[tokio::test]
async fn a_pinned_legacy_card_with_a_repeated_member_name_is_refused() {
    // Round-1 finding SEC-05, as it reaches an UNOPTED 0.3 peer: the shared card
    // verifier refuses a repeated member name at any depth, so a pinned legacy
    // card that used to verify under last-name-wins parsing is now refused. The
    // wire bytes to a well-formed peer are unchanged; this is a hardening refusal.
    let key = signer();
    let signed = key.sign(&legacy_card("http://127.0.0.1:1/rpc"));
    let repeated = signed.replacen('{', "{\"name\":\"EVIL\",", 1);
    assert_ne!(repeated, signed);
    let good = peer_serving(
        {
            let signed = signed.clone();
            move |_| signed.clone()
        },
        |seen| rpc_err(seen, -32603, "x"),
    )
    .await;
    let bad = peer_serving(move |_| repeated.clone(), |seen| rpc_err(seen, -32603, "x")).await;
    let rig = boot(vec![
        spec("good", &good.origin, false).with_pinned_key(Some(key.pin())),
        spec("bad", &bad.origin, false).with_pinned_key(Some(key.pin())),
    ])
    .await;
    assert!(
        rig.ready("good").await,
        "control: the same card without the repeat verifies"
    );
    assert!(!rig.ready("bad").await, "a repeated member name is refused");
}

#[tokio::test]
async fn a_legacy_get_or_cancel_reply_for_another_task_or_kind_is_refused() {
    // Round-1 findings CE-01/SEC-03/SEC-04, as they reach an UNOPTED 0.3 peer:
    // the answer to tasks/get and tasks/cancel must be a task, of the requested
    // id. A legacy peer that answered something else used to be believed.
    let peer = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| {
            let asked = seen.json()["params"]["id"].as_str().unwrap_or_default().to_owned();
            match asked.as_str() {
                "right" => rpc_ok(seen, legacy_task("right", "completed")),
                "no-kind" => rpc_ok(seen, json!({"id": "no-kind", "status": {"state": "completed"}})),
                "other-id" => rpc_ok(seen, legacy_task("someone-else", "completed")),
                "other-kind" => rpc_ok(
                    seen,
                    json!({"kind": "message", "id": "other-kind", "status": {"state": "completed"}}),
                ),
                _ => rpc_err(seen, -32001, "Task not found"),
            }
        },
    )
    .await;
    let rig = boot(vec![spec("legacy", &peer.origin, false)]).await;
    let transport = transport(&rig, "legacy").await;
    for id in ["right", "no-kind"] {
        assert!(transport.tasks_get(id).await.is_ok(), "control {id}");
        assert!(transport.tasks_cancel(id).await.is_ok(), "control {id}");
    }
    for id in ["other-id", "other-kind"] {
        assert!(transport.tasks_get(id).await.is_err(), "{id} get");
        assert!(transport.tasks_cancel(id).await.is_err(), "{id} cancel");
    }
}

#[tokio::test]
async fn an_opted_out_peer_and_an_item_bearing_answer_never_start_an_observer() {
    // CE-06 remainder, structural: the observer is counted where it is spawned,
    // so "never started" is read from a counter, not from a quiet interval.
    let working_legacy = peer_serving(
        |origin| legacy_card(&format!("{origin}/rpc")).to_string(),
        |seen| rpc_ok(seen, legacy_task("t-legacy", "working")),
    )
    .await;
    let item_bearing = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| {
            rpc_ok(
                seen,
                json!({"task": {"id": "t-item", "contextId": "c",
                                "status": {"state": "TASK_STATE_WORKING"},
                                "metadata": {"x-rustain-item-id": "ri_abcdefghijklmnopqrstuvwxyz012345"}}}),
            )
        },
    )
    .await;
    let item_less = peer_serving(
        |origin| native_card(&format!("{origin}/rpc")).to_string(),
        |seen| send_task(seen, "t-plain", "TASK_STATE_WORKING"),
    )
    .await;
    let rig = boot(vec![
        spec("opted-out", &working_legacy.origin, false),
        spec("item", &item_bearing.origin, true),
        spec("plain", &item_less.origin, true),
    ])
    .await;
    let started = || rig.egress.runtime().observers_started();
    assert_eq!(
        rig.send("opted-out", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert_eq!(
        started(),
        0,
        "a peer that is not opted in is never observed"
    );
    assert_eq!(rig.send("item", "go").await, RecipientOutcome::Delivered);
    assert_eq!(started(), 0, "an item-bearing send is never observed");
    // Positive control: the counter does move for an opted-in, item-less task.
    assert_eq!(
        rig.send("plain", "go").await,
        RecipientOutcome::AcceptedWithoutItem
    );
    assert_eq!(started(), 1);
}
