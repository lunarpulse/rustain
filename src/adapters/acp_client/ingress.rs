//! Bounded ingress and egress framing of one external ACP peer (Story 24.5, ADR-24-5-01
//! "Bound the untrusted stream before the SDK").
//!
//! The pinned SDK reads a peer's frames with `read_line` into a growing buffer and dispatches
//! them through unbounded queues, so a cap placed in a `Client` handler is too late. This
//! module sits between the peer's stdout and the SDK:
//!
//! * [`BoundedFrames`] frames the stream incrementally in storage bounded by
//!   [`IngressLimits::frame_bytes`] (delimiter included) and hands the SDK a complete frame
//!   only after its slot is reserved. A frame longer than the limit fails the attempt the
//!   moment byte `frame_bytes + 1` arrives, without waiting for a newline or end of file.
//! * A request frame holds one *callback slot* from admission until the reply (or error
//!   reply) the host writes for that id leaves through [`ObservedWrite`]; the
//!   `callbacks + 1`-th unanswered request fails the attempt.
//! * A `session/update` frame holds one *notification credit* from admission until the
//!   consumer reports it delivered ([`IngressState::notification_delivered`]); the
//!   `notifications + 1`-th undelivered one fails the attempt. A notification the SDK would
//!   not dispatch (unknown method, undecodable params) is dropped here and takes no credit.
//! * Any frame that is not a JSON-RPC object, and total ingress beyond
//!   [`IngressLimits::total_bytes`], fails the attempt.
//!
//! Only the offending attempt fails: the state is per attempt and the failure is an I/O error
//! on that attempt's reader.

use std::collections::HashSet;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use futures::io::{AsyncRead, AsyncWrite};
use serde::Deserialize;
use serde_json::value::RawValue;

/// The defaults of the owner-approved ADR (1 MiB per frame, 16 callbacks, 16 notifications).
pub const DEFAULT_FRAME_BYTES: usize = 1 << 20;
pub const DEFAULT_CALLBACKS: usize = 16;
pub const DEFAULT_NOTIFICATIONS: usize = 16;
/// What one attempt may ever send: a bound on total ingress, far above any honest turn.
pub const DEFAULT_TOTAL_BYTES: u64 = 64 << 20;

/// Per-attempt ingress limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngressLimits {
    /// One frame including its newline delimiter.
    pub frame_bytes: usize,
    /// Admitted requests not yet answered.
    pub callbacks: usize,
    /// Admitted `session/update` notifications not yet delivered.
    pub notifications: usize,
    /// Everything the peer may send in this attempt.
    pub total_bytes: u64,
}

impl Default for IngressLimits {
    fn default() -> Self {
        Self {
            frame_bytes: DEFAULT_FRAME_BYTES,
            callbacks: DEFAULT_CALLBACKS,
            notifications: DEFAULT_NOTIFICATIONS,
            total_bytes: DEFAULT_TOTAL_BYTES,
        }
    }
}

/// Why an attempt was failed at the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    FrameTooLarge,
    TooManyCallbacks,
    TooManyNotifications,
    TotalTooLarge,
    Malformed,
}

impl Violation {
    fn code(self) -> u8 {
        match self {
            Self::FrameTooLarge => 1,
            Self::TooManyCallbacks => 2,
            Self::TooManyNotifications => 3,
            Self::TotalTooLarge => 4,
            Self::Malformed => 5,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::FrameTooLarge,
            2 => Self::TooManyCallbacks,
            3 => Self::TooManyNotifications,
            4 => Self::TotalTooLarge,
            5 => Self::Malformed,
            _ => return None,
        })
    }
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FrameTooLarge => "the peer sent a frame beyond the agreed size",
            Self::TooManyCallbacks => "the peer has too many requests outstanding",
            Self::TooManyNotifications => "the peer has too many updates undelivered",
            Self::TotalTooLarge => "the peer sent more than one attempt may",
            Self::Malformed => "the peer sent a frame that is not a JSON-RPC message",
        })
    }
}

impl std::error::Error for Violation {}

/// Deterministic counters of the production boundary (what the limit tests read).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IngressStats {
    /// Bytes read from the peer.
    pub bytes_read: u64,
    /// Complete frames handed to the SDK.
    pub frames_admitted: u64,
    /// The largest number of bytes ever held for one unfinished or unadmitted frame.
    pub frame_high_water: usize,
    /// Most callbacks ever outstanding.
    pub callbacks_high_water: usize,
    /// Most notifications ever undelivered.
    pub notifications_high_water: usize,
    /// Notifications dropped at the boundary (unknown or undecodable).
    pub notifications_dropped: u64,
    /// Notifications admitted over the attempt's life.
    pub notifications_admitted: u64,
}

/// The shared, per-attempt boundary state.
#[derive(Debug)]
pub struct IngressState {
    limits: IngressLimits,
    violation: AtomicU8,
    bytes_read: AtomicU64,
    frames_admitted: AtomicU64,
    frame_high_water: AtomicUsize,
    callbacks_high_water: AtomicUsize,
    notifications_pending: AtomicUsize,
    notifications_high_water: AtomicUsize,
    notifications_dropped: AtomicU64,
    notifications_admitted: AtomicU64,
    callbacks: parking_lot::Mutex<HashSet<String>>,
}

impl IngressState {
    pub fn new(limits: IngressLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            violation: AtomicU8::new(0),
            bytes_read: AtomicU64::new(0),
            frames_admitted: AtomicU64::new(0),
            frame_high_water: AtomicUsize::new(0),
            callbacks_high_water: AtomicUsize::new(0),
            notifications_pending: AtomicUsize::new(0),
            notifications_high_water: AtomicUsize::new(0),
            notifications_dropped: AtomicU64::new(0),
            notifications_admitted: AtomicU64::new(0),
            callbacks: parking_lot::Mutex::new(HashSet::new()),
        })
    }

    /// The first violation, if the attempt was failed at the boundary.
    pub fn violation(&self) -> Option<Violation> {
        Violation::from_code(self.violation.load(Ordering::SeqCst))
    }

    fn fail(&self, violation: Violation) -> io::Error {
        let _ = self.violation.compare_exchange(
            0,
            violation.code(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        io::Error::new(io::ErrorKind::InvalidData, violation)
    }

    /// Requests admitted and not yet answered.
    pub fn callbacks_outstanding(&self) -> usize {
        self.callbacks.lock().len()
    }

    /// Notifications admitted and not yet delivered.
    pub fn notifications_pending(&self) -> usize {
        self.notifications_pending.load(Ordering::SeqCst)
    }

    /// The consumer delivered one admitted notification: its credit returns.
    pub fn notification_delivered(&self) {
        let _ = self
            .notifications_pending
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    }

    pub fn stats(&self) -> IngressStats {
        IngressStats {
            bytes_read: self.bytes_read.load(Ordering::SeqCst),
            frames_admitted: self.frames_admitted.load(Ordering::SeqCst),
            frame_high_water: self.frame_high_water.load(Ordering::SeqCst),
            callbacks_high_water: self.callbacks_high_water.load(Ordering::SeqCst),
            notifications_high_water: self.notifications_high_water.load(Ordering::SeqCst),
            notifications_dropped: self.notifications_dropped.load(Ordering::SeqCst),
            notifications_admitted: self.notifications_admitted.load(Ordering::SeqCst),
        }
    }

    fn admit_request(&self, id: String) -> Result<(), io::Error> {
        let mut callbacks = self.callbacks.lock();
        if callbacks.len() >= self.limits.callbacks || !callbacks.insert(id) {
            // A duplicate live id is as hostile as an excess one: the reply could not be
            // matched to one slot.
            drop(callbacks);
            return Err(self.fail(Violation::TooManyCallbacks));
        }
        self.callbacks_high_water
            .fetch_max(callbacks.len(), Ordering::SeqCst);
        Ok(())
    }

    fn admit_notification(&self) -> Result<(), io::Error> {
        let pending = self.notifications_pending.fetch_add(1, Ordering::SeqCst) + 1;
        if pending > self.limits.notifications {
            self.notifications_pending.fetch_sub(1, Ordering::SeqCst);
            return Err(self.fail(Violation::TooManyNotifications));
        }
        self.notifications_high_water
            .fetch_max(pending, Ordering::SeqCst);
        self.notifications_admitted.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn release_callback(&self, id: &str) {
        self.callbacks.lock().remove(id);
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    method: Option<std::borrow::Cow<'a, str>>,
    /// Whether the member is present at all: `"result":null` is a reply too.
    #[serde(default, deserialize_with = "present")]
    result: bool,
    #[serde(default, deserialize_with = "present")]
    error: bool,
}

/// A request id by its decoded value: `"a"` and `"\u0061"` are the same id.
fn id_key(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .map_or_else(|_| raw.to_owned(), |v| v.to_string())
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

/// What the SDK would do with `session/update` params, checked at the boundary.
#[derive(Deserialize)]
struct UpdateParams {
    #[allow(dead_code)]
    params: agent_client_protocol::SessionNotification,
}

/// The reader the SDK sees: complete, admitted frames only.
pub struct BoundedFrames<R> {
    inner: R,
    state: Arc<IngressState>,
    /// The unfinished frame (never longer than the frame limit).
    frame: Vec<u8>,
    /// Admitted frames not yet read by the SDK, and how much of them it has.
    ready: Vec<u8>,
    ready_at: usize,
    scratch: Box<[u8; 8192]>,
    eof: bool,
}

impl<R> BoundedFrames<R> {
    pub fn new(inner: R, state: Arc<IngressState>) -> Self {
        Self {
            inner,
            state,
            frame: Vec::new(),
            ready: Vec::new(),
            ready_at: 0,
            scratch: Box::new([0; 8192]),
            eof: false,
        }
    }

    /// Classify one complete frame (delimiter included) and reserve its slot.
    fn admit(&mut self) -> Result<(), io::Error> {
        let body = &self.frame[..self.frame.len() - 1];
        let envelope: Envelope<'_> =
            serde_json::from_slice(body).map_err(|_| self.state.fail(Violation::Malformed))?;
        let forward = match (envelope.id, envelope.method.as_deref()) {
            (Some(id), Some(_)) => {
                self.state.admit_request(id_key(id.get()))?;
                true
            }
            (None, Some("session/update")) => {
                if serde_json::from_slice::<UpdateParams>(body).is_ok() {
                    self.state.admit_notification()?;
                    true
                } else {
                    self.state
                        .notifications_dropped
                        .fetch_add(1, Ordering::SeqCst);
                    false
                }
            }
            (None, Some(_)) => {
                self.state
                    .notifications_dropped
                    .fetch_add(1, Ordering::SeqCst);
                false
            }
            (Some(_), None) if envelope.result || envelope.error => true,
            _ => return Err(self.state.fail(Violation::Malformed)),
        };
        if forward {
            self.state.frames_admitted.fetch_add(1, Ordering::SeqCst);
            self.ready.extend_from_slice(&self.frame);
        }
        self.frame.clear();
        Ok(())
    }

    /// Feed `chunk` through the framer.
    fn feed(&mut self, chunk_len: usize) -> Result<(), io::Error> {
        let limit = self.state.limits.frame_bytes;
        let mut at = 0;
        while at < chunk_len {
            let rest = &self.scratch[at..chunk_len];
            let (take, complete) = match rest.iter().position(|b| *b == b'\n') {
                Some(newline) => (newline + 1, true),
                None => (rest.len(), false),
            };
            if self.frame.len() + take > limit {
                // Byte `limit + 1` of an undelimited or oversized frame: refuse now. The
                // bytes that did not fit were never stored.
                return Err(self.state.fail(Violation::FrameTooLarge));
            }
            self.frame.extend_from_slice(&self.scratch[at..at + take]);
            self.state
                .frame_high_water
                .fetch_max(self.frame.len(), Ordering::SeqCst);
            at += take;
            if complete {
                self.admit()?;
            }
        }
        Ok(())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for BoundedFrames<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        loop {
            if this.state.violation().is_some() {
                return Poll::Ready(Err(this
                    .state
                    .violation()
                    .map(|v| io::Error::new(io::ErrorKind::InvalidData, v))
                    .expect("checked")));
            }
            if this.ready_at < this.ready.len() {
                let n = out.len().min(this.ready.len() - this.ready_at);
                out[..n].copy_from_slice(&this.ready[this.ready_at..this.ready_at + n]);
                this.ready_at += n;
                if this.ready_at == this.ready.len() {
                    this.ready.clear();
                    this.ready_at = 0;
                }
                return Poll::Ready(Ok(n));
            }
            if this.eof {
                return Poll::Ready(Ok(0));
            }
            let read = {
                let Self { inner, scratch, .. } = &mut *this;
                match Pin::new(inner).poll_read(cx, &mut scratch[..]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(n)) => n,
                }
            };
            if read == 0 {
                this.eof = true;
                // An unfinished frame at end of file is never admitted.
                continue;
            }
            let total = this
                .state
                .bytes_read
                .fetch_add(read as u64, Ordering::SeqCst)
                + read as u64;
            if total > this.state.limits.total_bytes {
                return Poll::Ready(Err(this.state.fail(Violation::TotalTooLarge)));
            }
            if let Err(e) = this.feed(read) {
                return Poll::Ready(Err(e));
            }
        }
    }
}

/// The writer the SDK sees: frames pass through unchanged, and a reply to an admitted
/// request returns that request's callback slot.
pub struct ObservedWrite<W> {
    inner: W,
    state: Arc<IngressState>,
    frame: Vec<u8>,
}

impl<W> ObservedWrite<W> {
    pub fn new(inner: W, state: Arc<IngressState>) -> Self {
        Self {
            inner,
            state,
            frame: Vec::new(),
        }
    }

    fn observe(&mut self, written: &[u8]) {
        for byte in written {
            if *byte == b'\n' {
                if let Ok(envelope) = serde_json::from_slice::<Envelope<'_>>(&self.frame)
                    && envelope.method.is_none()
                    && (envelope.result || envelope.error)
                    && let Some(id) = envelope.id
                {
                    self.state.release_callback(&id_key(id.get()));
                }
                self.frame.clear();
            } else {
                self.frame.push(*byte);
            }
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ObservedWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                this.observe(&buf[..n]);
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::{AsyncReadExt as _, AsyncWriteExt as _, Cursor};

    fn read_all(input: Vec<u8>, limits: IngressLimits) -> (io::Result<Vec<u8>>, Arc<IngressState>) {
        let state = IngressState::new(limits);
        let mut reader = BoundedFrames::new(Cursor::new(input), state.clone());
        let mut out = Vec::new();
        let result = futures::executor::block_on(reader.read_to_end(&mut out)).map(|_| out);
        (result, state)
    }

    fn request(id: u64) -> Vec<u8> {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"fs/read_text_file\",\"params\":{{}}}}\n"
        )
        .into_bytes()
    }

    fn update() -> Vec<u8> {
        br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#
            .iter()
            .copied()
            .chain(*b"\n")
            .collect()
    }

    #[test]
    fn an_undelimited_frame_fails_at_the_first_excess_byte_with_bounded_storage() {
        let limits = IngressLimits {
            frame_bytes: 1024,
            ..IngressLimits::default()
        };
        // Never a newline: the peer would otherwise keep a line open forever.
        let (result, state) = read_all(vec![b'a'; 1025], limits);
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::FrameTooLarge));
        assert!(
            state.stats().frame_high_water <= 1024,
            "{:?}",
            state.stats()
        );
    }

    #[test]
    fn a_frame_of_exactly_the_limit_including_its_delimiter_is_admitted() {
        let limits = IngressLimits {
            frame_bytes: 4096,
            ..IngressLimits::default()
        };
        let mut frame = br#"{"jsonrpc":"2.0","id":1,"result":""#.to_vec();
        let pad = 4096 - frame.len() - 3;
        frame.extend(std::iter::repeat_n(b'x', pad));
        frame.extend_from_slice(b"\"}\n");
        assert_eq!(frame.len(), 4096);
        let (result, state) = read_all(frame.clone(), limits);
        assert_eq!(result.unwrap(), frame);
        assert_eq!(state.violation(), None);
        assert_eq!(state.stats().frame_high_water, 4096);
        // One byte more is refused.
        let mut over = frame;
        over.insert(over.len() - 3, b'x');
        let (result, state) = read_all(over, limits);
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::FrameTooLarge));
    }

    #[test]
    fn the_seventeenth_unanswered_request_fails_and_the_sixteenth_does_not() {
        let mut sixteen = Vec::new();
        for id in 0..16 {
            sixteen.extend(request(id));
        }
        let (result, state) = read_all(sixteen.clone(), IngressLimits::default());
        assert!(result.is_ok());
        assert_eq!(state.stats().callbacks_high_water, 16);
        assert_eq!(state.callbacks_outstanding(), 16);
        let mut seventeen = sixteen;
        seventeen.extend(request(16));
        let (result, state) = read_all(seventeen, IngressLimits::default());
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::TooManyCallbacks));
        assert_eq!(state.stats().callbacks_high_water, 16);
    }

    #[test]
    fn a_reply_written_for_an_id_returns_its_slot_and_a_reply_to_nothing_changes_nothing() {
        let state = IngressState::new(IngressLimits::default());
        let mut reader = BoundedFrames::new(Cursor::new(request(7)), state.clone());
        let mut sink = Vec::new();
        futures::executor::block_on(reader.read_to_end(&mut sink)).unwrap();
        assert_eq!(state.callbacks_outstanding(), 1);
        let mut writer = ObservedWrite::new(Cursor::new(Vec::new()), state.clone());
        futures::executor::block_on(async {
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":null}\n")
                .await
                .unwrap();
        });
        assert_eq!(state.callbacks_outstanding(), 1);
        futures::executor::block_on(async {
            // A reply split across writes is still matched when its newline arrives.
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,")
                .await
                .unwrap();
            assert_eq!(state.callbacks_outstanding(), 1);
            writer.write_all(b"\"result\":null}\n").await.unwrap();
        });
        assert_eq!(state.callbacks_outstanding(), 0);
    }

    #[test]
    fn a_reply_matches_its_request_by_the_decoded_id() {
        let state = IngressState::new(IngressLimits::default());
        let mut reader = BoundedFrames::new(
            Cursor::new(
                b"{\"jsonrpc\":\"2.0\",\"id\":\"\\u0061\",\"method\":\"fs/read_text_file\",\"params\":{}}\n"
                    .to_vec(),
            ),
            state.clone(),
        );
        let mut sink = Vec::new();
        futures::executor::block_on(reader.read_to_end(&mut sink)).unwrap();
        assert_eq!(state.callbacks_outstanding(), 1);
        let mut writer = ObservedWrite::new(Cursor::new(Vec::new()), state.clone());
        futures::executor::block_on(async {
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"a\",\"result\":{}}\n")
                .await
                .unwrap();
        });
        assert_eq!(state.callbacks_outstanding(), 0);
    }

    #[test]
    fn notification_credit_is_held_until_delivery_and_excess_fails() {
        let mut sixteen = Vec::new();
        for _ in 0..16 {
            sixteen.extend(update());
        }
        let (result, state) = read_all(sixteen.clone(), IngressLimits::default());
        assert!(result.is_ok());
        assert_eq!(state.notifications_pending(), 16);
        for _ in 0..16 {
            state.notification_delivered();
        }
        assert_eq!(state.notifications_pending(), 0);
        state.notification_delivered();
        assert_eq!(state.notifications_pending(), 0, "credit never underflows");
        let mut seventeen = sixteen;
        seventeen.extend(update());
        let (result, state) = read_all(seventeen, IngressLimits::default());
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::TooManyNotifications));
    }

    #[test]
    fn unknown_or_undecodable_notifications_are_dropped_without_credit() {
        let mut input = Vec::new();
        input.extend(*b"{\"jsonrpc\":\"2.0\",\"method\":\"unknown/thing\",\"params\":{}}\n");
        input.extend(
            *b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"bad\":1}}\n",
        );
        input.extend(update());
        let (result, state) = read_all(input, IngressLimits::default());
        let out = result.unwrap();
        assert_eq!(out, update(), "only the decodable update reaches the SDK");
        assert_eq!(state.stats().notifications_dropped, 2);
        assert_eq!(state.notifications_pending(), 1);
    }

    #[test]
    fn non_json_rpc_frames_and_excess_total_fail_the_attempt() {
        let (result, state) = read_all(b"not json\n".to_vec(), IngressLimits::default());
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::Malformed));
        let (result, state) = read_all(b"[1,2]\n".to_vec(), IngressLimits::default());
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::Malformed));
        let limits = IngressLimits {
            total_bytes: 100,
            ..IngressLimits::default()
        };
        let mut input = Vec::new();
        for id in 0..5 {
            input.extend(
                format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}\n").into_bytes(),
            );
        }
        let (result, state) = read_all(input, limits);
        assert!(result.is_err());
        assert_eq!(state.violation(), Some(Violation::TotalTooLarge));
    }

    #[test]
    fn frames_split_across_reads_are_reassembled_before_admission() {
        let state = IngressState::new(IngressLimits::default());
        struct Dribble(Vec<u8>, usize);
        impl AsyncRead for Dribble {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                out: &mut [u8],
            ) -> Poll<io::Result<usize>> {
                let at = self.1;
                if at >= self.0.len() {
                    return Poll::Ready(Ok(0));
                }
                out[0] = self.0[at];
                self.1 += 1;
                Poll::Ready(Ok(1))
            }
        }
        let mut reader = BoundedFrames::new(Dribble(request(3), 0), state.clone());
        let mut out = Vec::new();
        futures::executor::block_on(reader.read_to_end(&mut out)).unwrap();
        assert_eq!(out, request(3));
        assert_eq!(state.stats().frames_admitted, 1);
    }
}
