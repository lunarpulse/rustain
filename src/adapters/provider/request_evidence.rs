//! Actual-request evidence for one conversation item (Story 26.3, ADR-26-3-01 §5).
//!
//! A peer item that rides a provider request is *admitted* only when the provider
//! adapter itself saw remote acceptance of the serialized request that contains
//! it. The runtime's own `sent()`, a local stream allocation and a transport ACK
//! prove nothing here. The runtime scopes one [`RequestEvidence`] around the
//! provider call; an adapter binds it to the bytes it is about to send
//! ([`bind_current`]) and reports what it can prove:
//!
//! * [`Witness::NotWritten`]: the adapter proved no request byte left this host
//!   (connect failure, request never built). The provider saw zero requests.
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
    marker: Vec<u8>,
    state: AtomicU8,
    observer: Observer,
}

impl RequestEvidence {
    /// `marker` is the item's printable id; it must occur in the serialized
    /// request for an adapter exchange to count as carrying the item.
    pub fn new(marker: &str, observer: impl Fn(Witness) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            marker: marker.as_bytes().to_vec(),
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
    /// not contain the item: that exchange proves nothing about it.
    #[must_use]
    pub fn bind(self: &Arc<Self>, serialized: &[u8]) -> Option<Exchange> {
        let marker = self.marker.as_slice();
        let carries = !marker.is_empty() && serialized.windows(marker.len()).any(|w| w == marker);
        carries.then(|| Exchange(Arc::clone(self)))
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
            RequestEvidence::new("m-1", move |w| log.lock().push(w)),
            seen,
        )
    }

    #[test]
    fn an_exchange_without_the_item_proves_nothing() {
        let (sink, seen) = sink();
        assert!(sink.bind(b"{\"messages\":[]}").is_none());
        assert_eq!(sink.witness(), Witness::Unknown);
        assert!(seen.lock().is_empty());
    }

    #[test]
    fn witnesses_only_move_up_and_each_advance_is_seen_once() {
        let (sink, seen) = sink();
        let exchange = sink.bind(b"body m-1 body").expect("carries the marker");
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
        sink.bind(b"m-1").unwrap().sent(false);
        assert_eq!(sink.witness(), Witness::NotWritten);
        assert_eq!(*seen.lock(), vec![Witness::NotWritten]);
    }

    #[tokio::test]
    async fn the_sink_is_visible_only_inside_its_scope() {
        let (sink, _) = sink();
        assert!(bind_current(b"m-1").is_none());
        let inside = scope(sink, async { bind_current(b"m-1").is_some() }).await;
        assert!(inside);
        assert!(bind_current(b"m-1").is_none());
    }
}
