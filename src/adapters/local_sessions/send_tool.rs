//! The model-facing `send_session_message` tool (Story 27.1, slice 2; ADR-27-1-02).
//!
//! It lets a model send plain text, ask a question or answer an open ask to one other
//! live session of the same account, named by a selector from `list_sessions`, and
//! nothing else: it cannot name a different sender, answer a permission prompt or
//! decide a held message, and it cannot interrupt (`interrupt` is not offered and is
//! refused when forced). The recipient's own operator decides whether the sender may
//! target it at all; this tool only reports what the link said.
//!
//! The answer says that the message was handed over, never that it was delivered:
//! queued, held, admitted and answered are receipts that arrive later. Nothing but the
//! first eight characters of a selector, a thread and a message identifier appears in
//! any text: no path, PID, scope or key.
//!
//! A daemon registers it, beside `list_sessions`, only when launched with the opt-in and
//! once its sender exists ([`SendSlot`]); the model's call is then judged as an outward
//! act like `converse_with_peer`, and the recipient's operator still decides whether
//! this session may send to it at all.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;

use super::link::{LocalLink, LocalSend, LocalSubmitted, receipt_words};
use crate::domain::errors::ToolError;
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, AttemptId, DeliveryIntent, DeliveryMode, DeliveryReceipt, LocalAuthor,
    MAX_BODY_BYTES, NotSentReason, ThreadId,
};
use crate::domain::models::{ToolDefinition, ToolResult};
use crate::domain::ports::conversation_delivery::SubmitError;

/// The tool's name in the model's catalogue.
pub use crate::domain::models::SEND_SESSION_MESSAGE_TOOL_NAME;

/// The longest the tool waits, after the send, for the first verdict of that attempt. The
/// exchange itself is bounded at one second; the wait never delays or repeats the send.
const VERDICT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Length of a selector: 32 lowercase hexadecimal characters.
const SELECTOR_LEN: usize = 32;

/// What the tool needs from the local link: one submit and the open asks a named
/// session put to this one. [`LocalLink`] is the production implementation; the seam
/// lets a test drive the tool without a mesh.
#[async_trait]
pub trait SessionSend: Send + Sync {
    async fn submit(&self, request: LocalSend) -> Result<LocalSubmitted, SubmitError>;

    /// Open asks the session that `selector` currently names put to this one.
    fn open_asks_from(&self, selector: &str) -> Vec<(AskHandle, AskAddressee)>;

    /// The first verdict of `attempt`, waiting at most `wait` for the change notification
    /// that brings it; `None` when there is none yet.
    async fn first_verdict(
        &self,
        attempt: &AttemptId,
        wait: std::time::Duration,
    ) -> Option<DeliveryReceipt>;
}

#[async_trait]
impl SessionSend for LocalLink {
    async fn submit(&self, request: LocalSend) -> Result<LocalSubmitted, SubmitError> {
        LocalLink::submit(self, request).await
    }

    fn open_asks_from(&self, selector: &str) -> Vec<(AskHandle, AskAddressee)> {
        LocalLink::open_asks_from(self, selector)
    }

    async fn first_verdict(
        &self,
        attempt: &AttemptId,
        wait: std::time::Duration,
    ) -> Option<DeliveryReceipt> {
        let observation = self.observe(attempt, 0, wait).await?;
        observation
            .events
            .into_iter()
            .find(|event| !event.late)
            .map(|event| event.receipt)
    }
}

/// Where the daemon's tool set finds this session's sender. The tool set is composed on
/// first activity and the sender when the mesh starts, in either order, so the tool is
/// offered exactly when the slot holds a sender: a daemon that never binds one (no
/// opt-in, no receiver) never offers it, and nothing else fills it.
#[derive(Clone, Default)]
pub struct SendSlot(Arc<OnceLock<Arc<dyn SessionSend>>>);

impl SendSlot {
    /// Bind the sender: `true` once.
    pub fn bind(&self, link: Arc<dyn SessionSend>) -> bool {
        self.0.set(link).is_ok()
    }

    /// The tool, once a sender is bound.
    #[must_use]
    pub fn tool(&self) -> Option<SendSessionMessage> {
        self.0
            .get()
            .map(|link| SendSessionMessage::new(Arc::clone(link)))
    }
}

impl std::fmt::Debug for SendSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendSlot")
            .field("bound", &self.0.get().is_some())
            .finish()
    }
}

pub struct SendSessionMessage {
    link: Arc<dyn SessionSend>,
}

/// The first verdict of an attempt in fixed words. Only what a receiver can say at once is
/// a verdict; anything else, including a connection that ended, is "no answer yet".
fn verdict_words(verdict: Option<&DeliveryReceipt>) -> String {
    match verdict {
        // A definite unknown: the frame may have been written, so it is never sent again
        // on the strength of this answer.
        Some(DeliveryReceipt::Unknown(_)) => "unknown: it may have reached that session, so \
             do not send it again blindly"
            .to_owned(),
        Some(
            receipt @ (DeliveryReceipt::Queued
            | DeliveryReceipt::Held(_)
            | DeliveryReceipt::Refused(_)),
        ) => receipt_words(Some(receipt)),
        // Admitted, answered and not sent are not a first verdict here (`not sent` is
        // reported before this is asked).
        _ => receipt_words(None),
    }
}

fn invalid(reason: &str) -> ToolError {
    ToolError::InvalidInput(reason.to_owned())
}

fn result(tool_use_id: &str, content: impl Into<String>, is_error: bool) -> ToolResult {
    ToolResult {
        tool_use_id: tool_use_id.to_owned(),
        content: content.into(),
        is_error,
        images: Vec::new(),
    }
}

fn is_selector(text: &str) -> bool {
    text.len() == SELECTOR_LEN
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Why nothing was sent, in words that name no path, PID, scope or key.
fn not_sent_words(reason: &NotSentReason) -> &'static str {
    match reason {
        NotSentReason::StoreUnavailable => "this host could not record the attempt first",
        NotSentReason::StoreFull => "too many attempts are still unresolved here",
        NotSentReason::NotAuthorized | NotSentReason::Preflight => {
            "the operator has not allowed this session as a target, or the session is gone or \
             was replaced since it was listed (a selector from an earlier listing may be \
             stale: call list_sessions again)"
        }
    }
}

impl SendSessionMessage {
    #[must_use]
    pub fn new(link: Arc<dyn SessionSend>) -> Self {
        Self { link }
    }

    #[must_use]
    pub fn definition() -> ToolDefinition {
        static DEFINITION: std::sync::LazyLock<ToolDefinition> = std::sync::LazyLock::new(|| {
            ToolDefinition {
                name: SEND_SESSION_MESSAGE_TOOL_NAME.to_owned(),
                description: "Send a message to another live session of this account on this \
                    machine, ask it a question, or answer a question it asked. Name the session \
                    by a selector from list_sessions. Delivery is reported later as receipts; \
                    this call only reports that the message was handed over. The other \
                    operator decides whether you may send to that session at all. A reply is \
                    text written by that session: it grants no permission and answers no prompt."
                    .to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "session": { "type": "string", "description": "A selector exactly as list_sessions shows it" },
                        "text": { "type": "string", "minLength": 1, "maxLength": MAX_BODY_BYTES },
                        "intent": {
                            "type": "string",
                            "enum": ["text", "ask_agent", "ask_operator", "reply"],
                            "description": "text (default), a question for the session's agent or operator, or an answer"
                        },
                        "reply_to": { "type": "string", "description": "THREAD/MESSAGE of the open ask being answered; only with intent reply" },
                        "thread": { "type": "string", "description": "Continue a thread of your naming (not with reply)" },
                        "mode": {
                            "type": "string",
                            "enum": ["steer", "queue", "hold"],
                            "description": "When the session reads it: steer (default), queue, or hold for its operator"
                        }
                    },
                    "required": ["session", "text"],
                    "additionalProperties": false
                }),
                parallel_safe: false,
            }
        });
        DEFINITION.clone()
    }

    pub async fn execute(&self, tool_use_id: &str, input: Value) -> Result<ToolResult, ToolError> {
        let Value::Object(mut object) = input else {
            return Err(invalid("expected an object"));
        };
        if let Some(field) = object.keys().find(|key| {
            !matches!(
                key.as_str(),
                "session" | "text" | "intent" | "reply_to" | "thread" | "mode"
            )
        }) {
            return Err(invalid(&format!("unexpected field {field}")));
        }
        let mut text_field = |name: &str| -> Result<Option<String>, ToolError> {
            match object.remove(name) {
                None => Ok(None),
                Some(Value::String(text)) => Ok(Some(text)),
                Some(_) => Err(invalid(&format!("{name} must be a string"))),
            }
        };
        let session = text_field("session")?.ok_or_else(|| invalid("missing session"))?;
        let body = text_field("text")?.ok_or_else(|| invalid("missing text"))?;
        let intent = text_field("intent")?;
        let reply_to = text_field("reply_to")?;
        let thread = text_field("thread")?;
        let mode = text_field("mode")?;
        if !is_selector(&session) {
            return Err(invalid(
                "session must be a selector exactly as list_sessions shows it",
            ));
        }
        if body.trim().is_empty() {
            return Err(invalid("text must be nonempty"));
        }
        if body.len() > MAX_BODY_BYTES {
            return Err(invalid(&format!(
                "text is {} bytes; the limit is {MAX_BODY_BYTES}",
                body.len()
            )));
        }
        let mode = match mode.as_deref() {
            None | Some("steer") => DeliveryMode::Steer,
            Some("queue") => DeliveryMode::Queue,
            Some("hold") => DeliveryMode::Hold,
            Some(_) => return Err(invalid("mode must be steer, queue or hold")),
        };
        let thread = match thread.as_deref().map(ThreadId::parse) {
            None => None,
            Some(Ok(thread)) => Some(thread),
            Some(Err(_)) => return Err(invalid("thread is not a valid identifier")),
        };
        let display = LocalLink::display_id(&session);
        let intent = match (intent.as_deref(), reply_to) {
            (None | Some("text"), None) => DeliveryIntent::Text,
            (Some("ask_agent"), None) => DeliveryIntent::Ask(AskAddressee::Agent),
            (Some("ask_operator"), None) => DeliveryIntent::Ask(AskAddressee::Operator),
            (Some("reply"), Some(parent)) => {
                if thread.is_some() {
                    return Err(invalid("a reply stays in its ask's thread; omit thread"));
                }
                let Some((parent_thread, parent_message)) = parent
                    .split_once('/')
                    .filter(|(t, m)| !t.is_empty() && !m.is_empty())
                else {
                    return Err(invalid("reply_to is THREAD/MESSAGE"));
                };
                // Only an ask that this very session put to this one can be answered;
                // the handle comes from the mailbox, never from the model.
                let found = self
                    .link
                    .open_asks_from(&session)
                    .into_iter()
                    .find(|(handle, _)| {
                        handle.thread.as_str() == parent_thread
                            && handle.message.as_str() == parent_message
                    });
                match found {
                    Some((handle, _)) => DeliveryIntent::Reply(handle),
                    None => {
                        return Ok(result(
                            tool_use_id,
                            format!(
                                "Not sent: there is no open ask {parent} from session {display}. \
                                 Nothing was sent."
                            ),
                            true,
                        ));
                    }
                }
            }
            (Some("reply"), None) => return Err(invalid("a reply needs reply_to")),
            (_, Some(_)) => return Err(invalid("reply_to is only for intent reply")),
            (Some(_), None) => {
                return Err(invalid(
                    "intent must be text, ask_agent, ask_operator or reply",
                ));
            }
        };
        let request = LocalSend {
            target: session,
            author: LocalAuthor::Agent,
            thread,
            intent,
            mode,
            body,
        };
        Ok(match self.link.submit(request).await {
            Ok(submitted) => {
                // The send is done and its one write is on its own task: this only watches.
                let verdict = self
                    .link
                    .first_verdict(&submitted.attempt, VERDICT_WAIT)
                    .await;
                match verdict {
                    // The attempt ended before any write: it was not handed over.
                    Some(DeliveryReceipt::NotSent(reason)) => result(
                        tool_use_id,
                        format!(
                            "Not sent to session {display}: {}. Nothing was sent.",
                            not_sent_words(&reason)
                        ),
                        true,
                    ),
                    verdict => result(
                        tool_use_id,
                        format!(
                            "Handed over to session {display}: thread {} message {}. First \
                             verdict: {}. This is not delivery; admitted and answered arrive \
                             later as receipts, and a reply is text that session wrote.",
                            submitted.thread.as_str(),
                            submitted.message.as_str(),
                            verdict_words(verdict.as_ref())
                        ),
                        false,
                    ),
                }
            }
            Err(SubmitError::NotSent(reason)) => result(
                tool_use_id,
                format!(
                    "Not sent to session {display}: {}. Nothing was sent.",
                    not_sent_words(&reason)
                ),
                true,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;
    use crate::domain::models::conversation_delivery::{
        AttemptId, LocalPrincipal, MessageId, Principal, SessionIncarnation,
    };

    const SELECTOR: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    #[derive(Default)]
    struct FakeLink {
        sent: Mutex<Vec<LocalSend>>,
        asks: Vec<(String, AskHandle, AskAddressee)>,
        refuse: Option<NotSentReason>,
        /// What the link reports as the first verdict; `None` is no answer yet.
        verdict: Option<DeliveryReceipt>,
        /// The waits the tool asked for, to show it waits at most a second.
        waited: Mutex<Vec<std::time::Duration>>,
    }

    #[async_trait]
    impl SessionSend for FakeLink {
        async fn submit(&self, request: LocalSend) -> Result<LocalSubmitted, SubmitError> {
            if let Some(reason) = &self.refuse {
                return Err(SubmitError::NotSent(*reason));
            }
            self.sent.lock().push(request);
            Ok(LocalSubmitted {
                attempt: AttemptId::parse("attempt-1").unwrap(),
                thread: ThreadId::parse("thread-1").unwrap(),
                message: MessageId::parse("message-1").unwrap(),
            })
        }

        fn open_asks_from(&self, selector: &str) -> Vec<(AskHandle, AskAddressee)> {
            self.asks
                .iter()
                .filter(|(from, _, _)| from == selector)
                .map(|(_, handle, addressee)| (handle.clone(), *addressee))
                .collect()
        }

        async fn first_verdict(
            &self,
            _: &AttemptId,
            wait: std::time::Duration,
        ) -> Option<DeliveryReceipt> {
            self.waited.lock().push(wait);
            self.verdict.clone()
        }
    }

    fn handle(thread: &str, message: &str) -> AskHandle {
        AskHandle {
            asker: Principal::Local(LocalPrincipal::parse("session-aaaa").unwrap()),
            asker_incarnation: SessionIncarnation::from_bytes([1; 16]),
            addressee: Principal::Local(LocalPrincipal::parse("session-bbbb").unwrap()),
            addressee_incarnation: SessionIncarnation::from_bytes([2; 16]),
            thread: ThreadId::parse(thread).unwrap(),
            message: MessageId::parse(message).unwrap(),
        }
    }

    fn tool(link: FakeLink) -> (SendSessionMessage, Arc<FakeLink>) {
        let link = Arc::new(link);
        (SendSessionMessage::new(link.clone()), link)
    }

    fn call(input: Value) -> Value {
        let mut input = input;
        input["session"] = SELECTOR.into();
        input
    }

    #[tokio::test]
    async fn every_invalid_input_is_refused_before_a_send() {
        let (tool, link) = tool(FakeLink {
            asks: vec![(SELECTOR.into(), handle("t1", "m1"), AskAddressee::Agent)],
            ..FakeLink::default()
        });
        let oversized = "x".repeat(MAX_BODY_BYTES + 1);
        let cases = [
            serde_json::json!("not an object"),
            serde_json::json!({ "text": "hi" }),
            serde_json::json!({ "session": SELECTOR }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "extra": 1 }),
            serde_json::json!({ "session": 7, "text": "hi" }),
            serde_json::json!({ "session": SELECTOR, "text": 7 }),
            serde_json::json!({ "session": "abc", "text": "hi" }),
            serde_json::json!({ "session": SELECTOR.to_uppercase(), "text": "hi" }),
            serde_json::json!({ "session": format!("{SELECTOR}0"), "text": "hi" }),
            serde_json::json!({ "session": SELECTOR, "text": "   " }),
            serde_json::json!({ "session": SELECTOR, "text": oversized }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "mode": "interrupt" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "mode": "later" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "thread": "a b" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "shout" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "reply" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "reply_to": "t1/m1" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "ask_agent", "reply_to": "t1/m1" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "reply", "reply_to": "t1" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "reply", "reply_to": "/m1" }),
            serde_json::json!({ "session": SELECTOR, "text": "hi", "intent": "reply", "reply_to": "t1/m1", "thread": "t1" }),
        ];
        for input in cases {
            let shown = input.to_string();
            let outcome = tool.execute("id", input).await;
            assert!(
                matches!(outcome, Err(ToolError::InvalidInput(_))),
                "{}: {outcome:?}",
                &shown[..shown.len().min(80)]
            );
        }
        assert!(link.sent.lock().is_empty());
    }

    #[tokio::test]
    async fn each_intent_and_mode_maps_to_the_request() {
        let (tool, link) = tool(FakeLink::default());
        let cases = [
            (
                serde_json::json!({ "text": "a" }),
                DeliveryIntent::Text,
                DeliveryMode::Steer,
            ),
            (
                serde_json::json!({ "text": "a", "intent": "text", "mode": "queue" }),
                DeliveryIntent::Text,
                DeliveryMode::Queue,
            ),
            (
                serde_json::json!({ "text": "a", "intent": "ask_agent", "mode": "hold" }),
                DeliveryIntent::Ask(AskAddressee::Agent),
                DeliveryMode::Hold,
            ),
            (
                serde_json::json!({ "text": "a", "intent": "ask_operator", "mode": "steer" }),
                DeliveryIntent::Ask(AskAddressee::Operator),
                DeliveryMode::Steer,
            ),
        ];
        for (input, intent, mode) in cases {
            let outcome = tool.execute("id", call(input)).await.unwrap();
            assert!(!outcome.is_error, "{}", outcome.content);
            let sent = link.sent.lock().pop().unwrap();
            assert_eq!(sent.target, SELECTOR);
            assert_eq!(sent.author, LocalAuthor::Agent);
            assert_eq!(sent.intent, intent);
            assert_eq!(sent.mode, mode);
            assert_eq!(sent.body, "a");
            assert!(sent.thread.is_none());
        }
        let outcome = tool
            .execute(
                "id",
                call(serde_json::json!({ "text": "a", "thread": "talk-1" })),
            )
            .await
            .unwrap();
        assert!(!outcome.is_error);
        let sent = link.sent.lock().pop().unwrap();
        assert_eq!(sent.thread.unwrap().as_str(), "talk-1");
    }

    #[tokio::test]
    async fn a_reply_answers_only_an_ask_the_named_session_asked() {
        let ask = handle("t1", "m1");
        let (tool, link) = tool(FakeLink {
            asks: vec![
                (SELECTOR.into(), ask.clone(), AskAddressee::Agent),
                (OTHER.into(), handle("t2", "m2"), AskAddressee::Operator),
            ],
            ..FakeLink::default()
        });
        let reply = |reply_to: &str| {
            call(serde_json::json!({ "text": "42", "intent": "reply", "reply_to": reply_to }))
        };

        let outcome = tool.execute("id", reply("t1/m1")).await.unwrap();
        assert!(!outcome.is_error, "{}", outcome.content);
        {
            let mut sent = link.sent.lock();
            assert_eq!(sent.len(), 1);
            let request = sent.pop().unwrap();
            assert_eq!(request.intent, DeliveryIntent::Reply(ask));
            assert!(request.thread.is_none());
        }

        // Unknown ask, wrong message of a known thread, and another session's ask.
        for unknown in ["t9/m9", "t1/m2", "t2/m2"] {
            let outcome = tool.execute("id", reply(unknown)).await.unwrap();
            assert!(outcome.is_error, "{unknown}");
            assert!(outcome.content.contains("Nothing was sent"), "{unknown}");
        }
        assert!(link.sent.lock().is_empty());
    }

    #[tokio::test]
    async fn the_answer_says_handed_over_not_delivered_and_shows_only_the_display_id() {
        let (tool, _) = tool(FakeLink::default());
        let outcome = tool
            .execute("id", call(serde_json::json!({ "text": "hello" })))
            .await
            .unwrap();
        assert_eq!(outcome.tool_use_id, "id");
        assert!(!outcome.is_error);
        let text = &outcome.content;
        assert!(text.contains("Handed over"));
        assert!(text.contains("not delivery"));
        assert!(text.contains("receipts"));
        assert!(text.contains("thread-1") && text.contains("message-1"));
        assert!(text.contains(&LocalLink::display_id(SELECTOR)));
        assert!(!text.contains(SELECTOR));
    }

    #[tokio::test]
    async fn the_answer_carries_the_first_verdict_in_fixed_words_after_waiting_at_most_a_second() {
        use crate::domain::models::conversation_delivery::{HeldReason, QuotaScope, RefusalReason};

        let cases = [
            (Some(DeliveryReceipt::Queued), "First verdict: queued."),
            (
                Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
                    scope: QuotaScope::Session,
                    limit: 3,
                    window_secs: 60,
                })),
                "First verdict: held: wake limit session 3 per 60 s.",
            ),
            (
                Some(DeliveryReceipt::Held(HeldReason::UnsolicitedDefault)),
                "First verdict: held: sent on its own, waits for the operator.",
            ),
            (
                Some(DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)),
                "First verdict: refused: declined by the receiving operator.",
            ),
            (
                Some(DeliveryReceipt::NotSent(NotSentReason::Preflight)),
                "Not sent to session",
            ),
            (None, "First verdict: no answer yet."),
            (
                Some(DeliveryReceipt::Unknown(
                    crate::domain::models::conversation_delivery::LastConfirmed::Nothing,
                )),
                "First verdict: unknown: it may have reached that session, so do not send it \
                 again blindly.",
            ),
        ];
        for (verdict, words) in cases {
            let (tool, link) = tool(FakeLink {
                verdict: verdict.clone(),
                ..FakeLink::default()
            });
            let outcome = tool
                .execute("id", call(serde_json::json!({ "text": "hello" })))
                .await
                .unwrap();
            assert!(
                outcome.content.contains(words),
                "{verdict:?}: {}",
                outcome.content
            );
            // Human words, never a Rust name.
            assert!(
                !outcome.content.contains("ConsentDeclined")
                    && !outcome.content.contains("Preflight")
                    && !outcome.content.contains("WakeLimit"),
                "{}",
                outcome.content
            );
            let not_sent = matches!(verdict, Some(DeliveryReceipt::NotSent(_)));
            assert_eq!(outcome.is_error, not_sent);
            // A send that never left is not "handed over"; every other verdict is.
            assert_eq!(!outcome.content.starts_with("Handed over"), not_sent);
            assert_eq!(outcome.content.contains("Nothing was sent"), not_sent);
            // One send, one watch, and the watch is bounded.
            assert_eq!(link.sent.lock().len(), 1);
            let waited = link.waited.lock().clone();
            assert_eq!(waited.len(), 1);
            assert!(waited[0] <= std::time::Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn a_refusal_says_nothing_was_sent_and_why() {
        for reason in [
            NotSentReason::StoreUnavailable,
            NotSentReason::StoreFull,
            NotSentReason::NotAuthorized,
            NotSentReason::Preflight,
        ] {
            let (tool, link) = tool(FakeLink {
                refuse: Some(reason),
                ..FakeLink::default()
            });
            let outcome = tool
                .execute("id", call(serde_json::json!({ "text": "hello" })))
                .await
                .unwrap();
            assert!(outcome.is_error, "{reason:?}");
            let text = &outcome.content;
            assert!(text.contains("Nothing was sent"), "{reason:?}: {text}");
            assert!(text.contains(&LocalLink::display_id(SELECTOR)));
            assert!(!text.contains(SELECTOR), "{reason:?}: {text}");
            assert!(link.sent.lock().is_empty());
            if matches!(
                reason,
                NotSentReason::NotAuthorized | NotSentReason::Preflight
            ) {
                assert!(text.contains("operator has not allowed"), "{text}");
                assert!(text.contains("earlier listing"), "{text}");
            }
        }
    }

    #[test]
    fn the_definition_offers_no_interrupt_and_requires_session_and_text() {
        let definition = SendSessionMessage::definition();
        assert_eq!(definition.name, SEND_SESSION_MESSAGE_TOOL_NAME);
        let schema = definition.input_schema.to_string();
        assert!(!schema.contains("interrupt"));
        assert!(!definition.parallel_safe);
        assert_eq!(
            definition.input_schema["required"],
            serde_json::json!(["session", "text"])
        );
        assert_eq!(
            definition.input_schema["properties"]["mode"]["enum"],
            serde_json::json!(["steer", "queue", "hold"])
        );
    }
}
