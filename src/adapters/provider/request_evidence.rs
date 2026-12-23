//! Actual-request evidence for one conversation item (Story 26.3, ADR-26-3-01 §5).
//!
//! A peer item that rides a provider request is *admitted* only when the provider
//! adapter itself saw remote acceptance of the serialized request that contains
//! it. The runtime's own `sent()`, a local stream allocation and a transport ACK
//! prove nothing here. The runtime scopes one [`RequestEvidence`] around the
//! provider call; an adapter binds it to the bytes it is about to send
//! ([`bind_current`]) and reports what it can prove. Binding is structural: the
//! request body must parse and its final message must carry the exact block the
//! runtime appended, so a decoy mention of the item's id elsewhere in the body (or
//! inside peer-controlled text) binds nothing.
//!
//! * [`Witness::NotWritten`]: the adapter proved no request byte left this host
//!   (connect failure, request never built). The provider saw zero requests. This
//!   is the evidence of *one physical attempt*: the call may still retry and be
//!   accepted, so the runtime hook treats it as provisional and only the call's
//!   final witness can refuse the item. Which rejections allow another physical
//!   send for a call that carries an item is fixed in `http_retry`: a connect-level
//!   failure (nothing written) and a 429 with the provider's own typed temporary
//!   throttle evidence; every other status, and any transport failure after a
//!   possible write, is never resent.
//! * [`Witness::Written`]: the request may have reached the provider. Ambiguous:
//!   a lost response after this point is never `NotWritten`, never retried, never
//!   admitted.
//! * [`Witness::Accepted`]: genuine acceptance of that exchange (for Anthropic, a
//!   successful response whose `message_start` decoded).
//!
//! The witnesses only move up. An adapter that never reports leaves
//! [`Witness::Unknown`] and [`StreamingProvider::supports_request_evidence`]
//! stays `false`, so the runtime never puts an item into its requests.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::domain::ports::StreamingProvider;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Witness {
    /// Nothing proven: not even that a request was built.
    Unknown = 0,
    /// Proven: no byte of the request left this host.
    NotWritten = 1,
    /// The request may have reached the provider; its fate is unknown.
    Written = 2,
    /// The provider accepted this exact exchange.
    Accepted = 3,
}

impl Witness {
    fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::NotWritten,
            2 => Self::Written,
            3 => Self::Accepted,
            _ => Self::Unknown,
        }
    }
}

type Observer = Box<dyn Fn(Witness) + Send + Sync>;

/// One item's evidence sink. The observer sees each *advance*, once.
pub struct RequestEvidence {
    block: String,
    state: AtomicU8,
    observer: Observer,
}

/// Whether `serialized` is a provider request body whose final user message carries
/// `block`: the message's text content (a plain string, or any of its text blocks)
/// contains the block as the runtime appended it.
fn carries_block(block: &str, serialized: &[u8]) -> bool {
    // Trailing whitespace is the one thing a serializer may normalise away.
    let needle = block.trim_end();
    if needle.is_empty() {
        return false;
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(serialized) else {
        return false;
    };
    let Some(last) = body
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| messages.last())
    else {
        return false;
    };
    if last.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return false;
    }
    match last.get("content") {
        Some(serde_json::Value::String(text)) => text.contains(needle),
        Some(serde_json::Value::Array(blocks)) => blocks.iter().any(|part| {
            part.get("text")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| text.contains(needle))
        }),
        _ => false,
    }
}

impl RequestEvidence {
    /// `block` is the exact text the runtime appends to the request's final user
    /// message for this item (its header carries an unguessable marker). An adapter
    /// exchange counts as carrying the item only when that message holds it.
    pub fn new(block: &str, observer: impl Fn(Witness) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            block: block.to_owned(),
            state: AtomicU8::new(Witness::Unknown as u8),
            observer: Box::new(observer),
        })
    }

    #[must_use]
    pub fn witness(&self) -> Witness {
        Witness::from_raw(self.state.load(Ordering::SeqCst))
    }

    fn advance(&self, to: Witness) {
        if self.state.fetch_max(to as u8, Ordering::SeqCst) < to as u8 {
            (self.observer)(to);
        }
    }

    /// Bind to the bytes of one physical request. `None` when those bytes do
    /// not carry the item's block as the request's own final message: that
    /// exchange proves nothing about it.
    #[must_use]
    pub fn bind(self: &Arc<Self>, serialized: &[u8]) -> Option<Exchange> {
        carries_block(&self.block, serialized).then(|| Exchange(Arc::clone(self)))
    }
}

/// One physical exchange that carries the item.
pub struct Exchange(Arc<RequestEvidence>);

impl Exchange {
    /// The send ended. `may_have_reached` is `false` only when the adapter can
    /// prove no request byte left this host.
    pub fn sent(&self, may_have_reached: bool) {
        self.0.advance(if may_have_reached {
            Witness::Written
        } else {
            Witness::NotWritten
        });
    }

    /// The provider accepted this exchange.
    pub fn accepted(&self) {
        self.0.advance(Witness::Accepted);
    }
}

tokio::task_local! {
    static CURRENT: Arc<RequestEvidence>;
}

/// Run `call` with `evidence` visible to the adapter (and only to it).
pub async fn scope<F: Future>(evidence: Arc<RequestEvidence>, call: F) -> F::Output {
    CURRENT.scope(evidence, call).await
}

/// The adapter's entry: the sink of the current provider call, bound to the
/// bytes about to be sent.
#[must_use]
pub fn bind_current(serialized: &[u8]) -> Option<Exchange> {
    CURRENT
        .try_with(|evidence| evidence.bind(serialized))
        .ok()
        .flatten()
}

/// Whether the connection-level failure of a send leaves it possibly delivered.
#[cfg(any(feature = "anthropic", feature = "openai", feature = "ollama"))]
#[must_use]
pub fn send_may_have_reached(error: &reqwest::Error) -> bool {
    !error.is_connect() && !error.is_builder()
}

/// Whether the provider that will serve `provider` can prove acceptance of an
/// exact request. A router answers for its active delegate.
#[must_use]
pub fn supports(provider: &Arc<dyn StreamingProvider>) -> bool {
    provider.delegate(None).map_or_else(
        || provider.supports_request_evidence(),
        |d| d.supports_request_evidence(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    fn sink() -> (Arc<RequestEvidence>, Arc<Mutex<Vec<Witness>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        (
            RequestEvidence::new("[conversation delivery conv.1.ab12]\nhello", move |w| {
                log.lock().push(w)
            }),
            seen,
        )
    }

    fn request(last_user: serde_json::Value, extra: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "system": extra,
            "messages": [
                {"role": "user", "content": "earlier"},
                {"role": "user", "content": last_user},
            ],
        }))
        .unwrap()
    }

    #[test]
    fn an_exchange_without_the_item_proves_nothing() {
        let (sink, seen) = sink();
        assert!(sink.bind(b"{\"messages\":[]}").is_none());
        assert_eq!(sink.witness(), Witness::Unknown);
        assert!(seen.lock().is_empty());
    }

    #[test]
    fn a_decoy_mention_of_the_marker_binds_nothing_but_the_real_block_does_in_either_shape() {
        let (sink, _) = sink();
        // The marker alone, in the system prompt, in an earlier message or as bare
        // text: none of it is the block the runtime appended to the final message.
        for decoy in [
            request(serde_json::json!("hi"), serde_json::json!("conv.1.ab12")),
            request(
                serde_json::json!("see [conversation delivery conv.1.ab12] only"),
                serde_json::json!(""),
            ),
            b"raw bytes mentioning [conversation delivery conv.1.ab12]\nhello".to_vec(),
        ] {
            assert!(sink.bind(&decoy).is_none());
        }
        // The block on an earlier message is not the delivered one either.
        let earlier = serde_json::to_vec(&serde_json::json!({"messages": [
            {"role": "user", "content": "[conversation delivery conv.1.ab12]\nhello"},
            {"role": "user", "content": "later"},
        ]}))
        .unwrap();
        assert!(sink.bind(&earlier).is_none());
        // The block as the final message's string, or as one of its text blocks.
        let string = request(
            serde_json::json!("tool says ok\n\n[conversation delivery conv.1.ab12]\nhello"),
            serde_json::json!(""),
        );
        assert!(sink.bind(&string).is_some());
        let blocks = request(
            serde_json::json!([
                {"type": "tool_result", "tool_use_id": "t", "content": "ok"},
                {"type": "text", "text": "[conversation delivery conv.1.ab12]\nhello"},
            ]),
            serde_json::json!(""),
        );
        assert!(sink.bind(&blocks).is_some());
    }

    #[test]
    fn witnesses_only_move_up_and_each_advance_is_seen_once() {
        let (sink, seen) = sink();
        let body = request(
            serde_json::json!("[conversation delivery conv.1.ab12]\nhello"),
            serde_json::json!(""),
        );
        let exchange = sink.bind(&body).expect("carries the block");
        exchange.sent(true);
        exchange.sent(false); // a later connect failure cannot undo a possible delivery
        assert_eq!(sink.witness(), Witness::Written);
        exchange.accepted();
        exchange.accepted();
        exchange.sent(false);
        assert_eq!(sink.witness(), Witness::Accepted);
        assert_eq!(*seen.lock(), vec![Witness::Written, Witness::Accepted]);
    }

    #[test]
    fn a_pre_write_failure_is_its_own_witness() {
        let (sink, seen) = sink();
        let body = request(
            serde_json::json!("[conversation delivery conv.1.ab12]\nhello"),
            serde_json::json!(""),
        );
        sink.bind(&body).unwrap().sent(false);
        assert_eq!(sink.witness(), Witness::NotWritten);
        assert_eq!(*seen.lock(), vec![Witness::NotWritten]);
    }

    #[tokio::test]
    async fn the_sink_is_visible_only_inside_its_scope() {
        let (sink, _) = sink();
        let body = request(
            serde_json::json!("[conversation delivery conv.1.ab12]\nhello"),
            serde_json::json!(""),
        );
        assert!(bind_current(&body).is_none());
        let inside = scope(sink, async { bind_current(&body).is_some() }).await;
        assert!(inside);
        assert!(bind_current(&body).is_none());
    }
}
