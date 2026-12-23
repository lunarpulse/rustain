//! HTTP attempts of one request: the OpenAI-wire policy (the HTTP half of the
//! Responses `Generic` retry policy, adapted from oh-my-pi utils/openai-http.ts)
//! plus the per-attempt identity alternate of a `RequestState`. The Messages
//! route has no HTTP-attempt policy: like omp, its retries are the provider
//! loop of `stream_retry`.
//!
//! MIT License
//!
//! Copyright (c) 2025 Mario Zechner
//! Copyright (c) 2025-2026 Can Bölük
//! Copyright (c) 2026 Stencil Labs, Inc.
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use reqwest::header::HeaderMap;

use super::request_profile::RequestState;
use crate::adapters::responses::retry;
use crate::domain::errors::ProviderError;

/// Total HTTP attempts (omp: `maxRetries: 5`).
const ATTEMPTS: u32 = 6;

/// Which responses are resent, and after how long.
#[derive(Debug)]
pub enum HttpRetryPolicy {
    /// 408/429/≥500 and transport errors; `min(500·2^n, 60 000)` ms or the retry
    /// hint; a hint above 60 000 ms, an admission 429 or a body-read timeout is
    /// surfaced at once.
    OpenAiWire,
}

pub static OPENAI_WIRE: HttpRetryPolicy = HttpRetryPolicy::OpenAiWire;

impl HttpRetryPolicy {
    /// Delay before retry number `n` (1-based) when no hint applies.
    fn default_delay(&self, n: u32) -> u64 {
        match self {
            Self::OpenAiWire => retry::generic_delay(n),
        }
    }

    /// The wait before retry number `n` (1-based) after a non-2xx response, or
    /// `None` when the response is final.
    pub fn status_delay(
        &self,
        n: u32,
        status: u16,
        headers: &HeaderMap,
        body: &str,
    ) -> Option<u64> {
        if n >= ATTEMPTS {
            return None;
        }
        match self {
            Self::OpenAiWire => {
                if !retry::retry_status(status)
                    || retry::admission_rejection(headers, body)
                    || retry::request_body_read_timeout(status, body)
                {
                    return None;
                }
                match retry::hint(headers, body, crate::infrastructure::utils::auth_now_ms()) {
                    Some(hint) if hint > retry::GENERIC_MAX_DELAY_MS => None,
                    Some(hint) => Some(hint),
                    None => Some(self.default_delay(n)),
                }
            }
        }
    }

    /// The wait before retry number `n` (1-based) after a transport error.
    pub fn transport_delay(&self, n: u32) -> Option<u64> {
        (n < ATTEMPTS).then(|| self.default_delay(n))
    }
}

/// The final answer of one logical HTTP exchange.
pub enum Outcome {
    Success(reqwest::Response),
    Failure {
        status: u16,
        headers: HeaderMap,
        /// At most [`MAX_ERROR_BODY`] bytes, read while streaming.
        body: String,
        /// The whole body fitted the bound and was read without error: only a
        /// complete body is evidence for effort negotiation.
        complete: bool,
    },
}

/// Bytes of an error body ever buffered (the rest is never read).
pub(crate) const MAX_ERROR_BODY: usize = 256 * 1024;

/// One logical request's physical-send allowance and absolute deadline: every
/// send that may have been billed (first send, retries, identity alternates,
/// corrected resends, pre-output replays) charges it (Story 22.1b).
#[derive(Debug)]
pub struct SendBudget {
    deadline: std::time::Instant,
    cap: u32,
    used: std::sync::atomic::AtomicU32,
}

impl SendBudget {
    pub fn new(deadline: std::time::Instant, cap: u32) -> Self {
        Self {
            deadline,
            cap,
            used: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// Charge one send; `false` = the deadline passed or the cap is spent.
    pub fn charge(&self) -> bool {
        use std::sync::atomic::Ordering;
        std::time::Instant::now() < self.deadline
            && self.used.fetch_add(1, Ordering::SeqCst) < self.cap
    }

    pub fn deadline(&self) -> std::time::Instant {
        self.deadline
    }

    pub fn used(&self) -> u32 {
        self.used.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// An error body, read while streaming up to [`MAX_ERROR_BODY`] bytes (lossy
/// UTF-8): a longer body stops being read and reports `complete = false`.
pub(crate) async fn bounded_text(
    mut response: reqwest::Response,
) -> Result<(String, bool), reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = MAX_ERROR_BODY - bytes.len();
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            return Ok((String::from_utf8_lossy(&bytes).into_owned(), false));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), true))
}

/// A failure before establishing the connection or building the request
/// reached no model. A failed send after that may already have generated.
pub(crate) fn possibly_billed_send(error: &reqwest::Error) -> bool {
    !error.is_connect() && !error.is_builder()
}

/// Whether a routed or limited call must NOT resend after this final status.
/// Any status but a 429 may have been served; a 429 is resendable only on the
/// provider's own typed temporary-throttle evidence, never on an opaque or
/// hard-quota answer (a terminal 429 followed by a retry-then-5xx would send
/// the turn to the next candidate after a terminal answer).
pub(crate) fn resend_forbidden_after(status: u16, body: &str) -> bool {
    resend_forbidden_given(super::ambiguous_resend_forbidden(), status, body)
}

fn resend_forbidden_given(forbidden: bool, status: u16, body: &str) -> bool {
    forbidden
        && (status != 429
            || !(super::temporary_throttle_evidence(body)
                && !crate::adapters::responses::events::usage_limit(body)))
}

/// A send failure after `ambiguous_retries` earlier possibly-billed attempts
/// of the same operation: a refused connection then proves nothing about the
/// whole operation, so it is no zero-spend proof (`Offline`, not `ConnectFailed`).
pub(crate) fn final_send_failure(error: reqwest::Error, ambiguous_retries: u8) -> FailedSend {
    let mut failed = FailedSend::from(error);
    if ambiguous_retries > 0 {
        failed.possibly_billed = true;
        if let ProviderError::ConnectFailed(text) = failed.error {
            failed.error = ProviderError::Offline(text);
        }
    }
    failed
}

/// Preserve the delivery fact lost when collapsing reqwest errors to text.
pub(crate) struct FailedSend {
    pub error: ProviderError,
    pub possibly_billed: bool,
}

impl From<ProviderError> for FailedSend {
    fn from(error: ProviderError) -> Self {
        Self {
            error,
            possibly_billed: false,
        }
    }
}

impl From<reqwest::Error> for FailedSend {
    fn from(error: reqwest::Error) -> Self {
        Self {
            possibly_billed: possibly_billed_send(&error),
            error: super::classify_send_error(&error),
        }
    }
}

/// Sends `request` (headers already set) under `policy`, consulting `state`
/// for one identity alternate on a 403/400 of each attempt. A transport error
/// that survives the policy is returned as `Err`.
pub async fn send(
    client: &reqwest::Client,
    request: &reqwest::Request,
    state: Option<&mut (dyn RequestState + '_)>,
    policy: Option<&HttpRetryPolicy>,
) -> Result<Outcome, ProviderError> {
    exchange(client, request, state, policy, &mut 0, None)
        .await
        .map(|(outcome, _)| outcome)
        .map_err(|failure| failure.error)
}

/// [`send`] for a stored request that provider re-issues send again: an
/// identity alternate that wins is written into `request`, so every later
/// re-issue of the same logical request sends the won identity directly
/// (omp rebuilds its headers from the learned identity on each re-issue).
pub(crate) async fn send_adopting(
    client: &reqwest::Client,
    request: &mut reqwest::Request,
    state: Option<&mut (dyn RequestState + '_)>,
    policy: Option<&HttpRetryPolicy>,
) -> Result<Outcome, FailedSend> {
    send_adopting_accounted(client, request, state, policy, &mut 0, None).await
}

/// The Chat open boundary also reports how many abandoned HTTP requests
/// could have incurred usage. Denials and failed connections are excluded.
pub(crate) async fn send_adopting_accounted(
    client: &reqwest::Client,
    request: &mut reqwest::Request,
    state: Option<&mut (dyn RequestState + '_)>,
    policy: Option<&HttpRetryPolicy>,
    ambiguous_retries: &mut u8,
    budget: Option<&SendBudget>,
) -> Result<Outcome, FailedSend> {
    let (outcome, won) =
        exchange(client, request, state, policy, ambiguous_retries, budget).await?;
    if let Some(won) = won {
        for (name, value) in &won {
            request.headers_mut().insert(name, value.clone());
        }
    }
    Ok(outcome)
}

/// Runs `work` under the request's absolute deadline, if it has a budget:
/// `None` when the deadline passed first. Without a budget nothing is bounded.
pub(crate) async fn by_deadline<F: std::future::Future>(
    budget: Option<&SendBudget>,
    work: F,
) -> Option<F::Output> {
    match budget {
        Some(budget) => {
            tokio::time::timeout_at(tokio::time::Instant::from_std(budget.deadline()), work)
                .await
                .ok()
        }
        None => Some(work.await),
    }
}

/// One logical exchange, and the headers of an identity alternate that won.
async fn exchange(
    client: &reqwest::Client,
    request: &reqwest::Request,
    mut state: Option<&mut (dyn RequestState + '_)>,
    policy: Option<&HttpRetryPolicy>,
    ambiguous_retries: &mut u8,
    budget: Option<&SendBudget>,
) -> Result<(Outcome, Option<HeaderMap>), FailedSend> {
    let charge = || {
        if budget.is_none_or(SendBudget::charge) {
            Ok(())
        } else {
            Err(FailedSend::from(ProviderError::ConnectionFailed(
                "Effort negotiation send budget exhausted".into(),
            )))
        }
    };
    let reuse = || {
        request
            .try_clone()
            .ok_or_else(|| ProviderError::Other("Could not reuse request body".into()))
    };
    let expired = || {
        FailedSend::from(ProviderError::ConnectionFailed(
            "Effort negotiation deadline passed".into(),
        ))
    };
    // A request that carries a peer conversation item reports every physical send
    // to its evidence sink: only a connect-level failure proves nothing was
    // written, a cut deadline or any response may have delivered it. The resend
    // gates below already refuse a possibly delivered request for such a call.
    let evidence = super::request_evidence::bind_current(
        request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .unwrap_or_default(),
    );
    // A request that carries a conversation item is never replayed once it may have been
    // delivered, whatever scope the caller set: a resend would be a second, unrecorded
    // delivery of a peer's message.
    let no_replay = || evidence.is_some() || super::ambiguous_resend_forbidden();
    let note = |sent: Option<&Result<reqwest::Response, reqwest::Error>>| {
        if let Some(exchange) = &evidence {
            exchange
                .sent(sent.is_none_or(|r| r.as_ref().map_or_else(possibly_billed_send, |_| true)));
        }
    };
    let mut retries = 0u32;
    loop {
        charge()?;
        // The first send keeps its own timeouts; every later send, backoff and error
        // body read of a negotiating request is bounded by its absolute deadline.
        let sent = if retries == 0 && budget.is_none_or(|b| b.used() <= 1) {
            Some(client.execute(reuse()?).await)
        } else {
            by_deadline(budget, client.execute(reuse()?)).await
        };
        note(sent.as_ref());
        let response = match sent.ok_or_else(expired)? {
            Ok(response) => response,
            Err(error) => {
                if let Some(delay) = policy
                    .and_then(|p| p.transport_delay(retries + 1))
                    .filter(|_| !(possibly_billed_send(&error) && no_replay()))
                {
                    retries += 1;
                    by_deadline(budget, tokio::time::sleep(retry::delay(delay)))
                        .await
                        .ok_or_else(expired)?;
                    *ambiguous_retries += u8::from(possibly_billed_send(&error));
                    continue;
                }
                return Err(final_send_failure(error, *ambiguous_retries));
            }
        };
        if response.status().is_success() {
            return Ok((Outcome::Success(response), None));
        }
        let mut status = response.status().as_u16();
        let mut headers = response.headers().clone();
        let (mut body, mut complete) = read_body(budget, response).await;
        // An identity alternate is a resend: a routed or limited call never makes
        // one after a status that may have been served.
        if matches!(status, 400 | 403)
            && !resend_forbidden_given(no_replay(), status, &body)
            && let Some(alternate) = state
                .as_deref_mut()
                .and_then(|state| state.alternate(status, body.as_bytes(), request.headers()))
        {
            let mut resend = reuse()?;
            for (name, value) in &alternate.headers {
                resend.headers_mut().insert(name, value.clone());
            }
            // omp: a resend that never answered settles nothing (the learned
            // identity stays); its transport error is retried like any other.
            charge()?;
            let resent = by_deadline(budget, client.execute(resend)).await;
            note(resent.as_ref());
            match resent.ok_or_else(expired)? {
                Ok(response) if response.status().is_success() => {
                    (alternate.settle)(true);
                    return Ok((Outcome::Success(response), Some(alternate.headers)));
                }
                Ok(response) => {
                    (alternate.settle)(false);
                    status = response.status().as_u16();
                    headers = response.headers().clone();
                    (body, complete) = read_body(budget, response).await;
                }
                Err(error) => {
                    if let Some(delay) = policy
                        .and_then(|p| p.transport_delay(retries + 1))
                        .filter(|_| !(possibly_billed_send(&error) && no_replay()))
                    {
                        retries += 1;
                        by_deadline(budget, tokio::time::sleep(retry::delay(delay)))
                            .await
                            .ok_or_else(expired)?;
                        *ambiguous_retries += u8::from(possibly_billed_send(&error));
                        continue;
                    }
                    return Err(final_send_failure(error, *ambiguous_retries));
                }
            }
        }
        if let Some(delay) = policy
            .and_then(|p| p.status_delay(retries + 1, status, &headers, &body))
            .filter(|_| !resend_forbidden_given(no_replay(), status, &body))
        {
            retries += 1;
            by_deadline(budget, tokio::time::sleep(retry::delay(delay)))
                .await
                .ok_or_else(expired)?;
            *ambiguous_retries += u8::from(status != 429);
            continue;
        }
        return Ok((
            Outcome::Failure {
                status,
                headers,
                body,
                complete,
            },
            None,
        ));
    }
}

/// An error body; an unreadable one reads `unknown`, as the single-attempt
/// transports always reported it.
async fn read_body(budget: Option<&SendBudget>, response: reqwest::Response) -> (String, bool) {
    by_deadline(budget, bounded_text(response))
        .await
        .and_then(Result::ok)
        .unwrap_or_else(|| ("unknown".to_owned(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn openai_wire_retries_transient_statuses_and_surfaces_long_hints() {
        let none = HeaderMap::new();
        let policy = &OPENAI_WIRE;
        assert_eq!(policy.status_delay(1, 503, &none, ""), Some(500));
        assert_eq!(policy.status_delay(2, 503, &none, ""), Some(1000));
        assert_eq!(policy.status_delay(1, 408, &none, ""), Some(500));
        assert_eq!(policy.status_delay(6, 503, &none, ""), None);
        assert_eq!(policy.status_delay(1, 409, &none, ""), None);
        assert_eq!(policy.status_delay(1, 400, &none, ""), None);
        assert_eq!(
            policy.status_delay(1, 429, &headers(&[("retry-after", "2")]), ""),
            Some(2000)
        );
        assert_eq!(
            policy.status_delay(1, 429, &headers(&[("retry-after", "120")]), ""),
            None
        );
        assert_eq!(
            policy.status_delay(
                1,
                429,
                &none,
                r#"{"error":{"rate_limit_type":"max_parallel_requests"}}"#
            ),
            None
        );
        assert_eq!(policy.transport_delay(1), Some(500));
        assert_eq!(policy.transport_delay(6), None);
    }

    #[test]
    fn a_routed_resend_needs_typed_temporary_evidence_for_a_429() {
        let typed = r#"{"error":{"type":"rate_limit_error"}}"#;
        let quota = r#"{"error":{"type":"insufficient_quota"}}"#;
        crate::adapters::provider::NO_AMBIGUOUS_RESEND.sync_scope(true, || {
            assert!(!resend_forbidden_after(429, typed));
            assert!(resend_forbidden_after(429, ""));
            assert!(resend_forbidden_after(429, quota));
            assert!(resend_forbidden_after(503, typed));
        });
        assert!(!resend_forbidden_after(429, ""));
        assert!(!resend_forbidden_after(503, ""));
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_zero_proof_only_without_earlier_billed_attempts() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let refused = || async {
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{port}/"))
                .send()
                .await
                .unwrap_err()
        };
        let clean = final_send_failure(refused().await, 0);
        assert!(matches!(clean.error, ProviderError::ConnectFailed(_)));
        assert!(!clean.possibly_billed);
        let after = final_send_failure(refused().await, 1);
        assert!(matches!(after.error, ProviderError::Offline(_)));
        assert!(after.possibly_billed);
    }

    // ── Story 22.1b security pins ───────────────────────────────────────────

    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn get(server: &MockServer) -> reqwest::Request {
        reqwest::Client::new().get(server.uri()).build().unwrap()
    }

    #[tokio::test]
    async fn story22_1b_an_error_body_is_bounded_while_streaming_and_flagged_incomplete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(400).set_body_string("x".repeat(MAX_ERROR_BODY * 3)),
            )
            .mount(&server)
            .await;
        let request = get(&server).await;
        let outcome = send_adopting_accounted(
            &reqwest::Client::new(),
            &mut { request },
            None,
            None,
            &mut 0,
            None,
        )
        .await
        .map_err(|e| e.error)
        .unwrap();
        let Outcome::Failure { body, complete, .. } = outcome else {
            panic!("a 400 is a failure")
        };
        assert_eq!(
            body.len(),
            MAX_ERROR_BODY,
            "never more than the bound is buffered"
        );
        assert!(!complete);
        // A small body is complete.
        let small = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("small"))
            .mount(&small)
            .await;
        let mut request = get(&small).await;
        let Ok(Outcome::Failure { body, complete, .. }) = send_adopting_accounted(
            &reqwest::Client::new(),
            &mut request,
            None,
            None,
            &mut 0,
            None,
        )
        .await
        else {
            panic!("a failure")
        };
        assert_eq!((body.as_str(), complete), ("small", true));
    }

    #[tokio::test]
    async fn story22_1b_every_physical_send_charges_the_budget_retries_included() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after-ms", "0"))
            .mount(&server)
            .await;
        let budget = SendBudget::new(
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            2,
        );
        let mut request = get(&server).await;
        let result = send_adopting_accounted(
            &reqwest::Client::new(),
            &mut request,
            None,
            Some(&OPENAI_WIRE),
            &mut 0,
            Some(&budget),
        )
        .await;
        assert!(matches!(
            result.map(|_| ()).map_err(|e| e.error),
            Err(ProviderError::ConnectionFailed(text)) if text.contains("send budget")
        ));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            2,
            "two sends were allowed, the third was refused before it left"
        );
    }

    struct Alternating;
    impl RequestState for Alternating {
        fn alternate(
            &mut self,
            _: u16,
            _: &[u8],
            _: &HeaderMap,
        ) -> Option<crate::adapters::provider::request_profile::Alternate> {
            Some(crate::adapters::provider::request_profile::Alternate {
                headers: HeaderMap::new(),
                settle: Box::new(|_| {}),
            })
        }
    }

    #[tokio::test]
    async fn story22_1b_an_identity_alternate_is_a_resend_a_routed_call_never_makes() {
        for (routed, want) in [(false, 2usize), (true, 1usize)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(403).set_body_string("denied"))
                .mount(&server)
                .await;
            let mut request = get(&server).await;
            let mut state = Alternating;
            let result = crate::adapters::provider::NO_AMBIGUOUS_RESEND
                .scope(
                    routed,
                    send_adopting_accounted(
                        &reqwest::Client::new(),
                        &mut request,
                        Some(&mut state),
                        None,
                        &mut 0,
                        None,
                    ),
                )
                .await;
            assert!(matches!(result, Ok(Outcome::Failure { status: 403, .. })));
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                want,
                "routed = {routed}"
            );
        }
    }

    #[tokio::test]
    async fn story22_4_work_past_the_requests_deadline_is_cut_off_and_unbudgeted_work_is_not() {
        let slow = || tokio::time::sleep(std::time::Duration::from_secs(30));
        assert!(by_deadline(None, async { 7 }).await == Some(7));
        let open = SendBudget::new(
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            8,
        );
        assert_eq!(by_deadline(Some(&open), async { 7 }).await, Some(7));
        let tight = SendBudget::new(
            std::time::Instant::now() + std::time::Duration::from_millis(30),
            8,
        );
        assert!(
            by_deadline(Some(&tight), slow()).await.is_none(),
            "a backoff or body read is cut off"
        );
    }
}
