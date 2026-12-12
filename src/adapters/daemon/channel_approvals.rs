//! Daemon side of channel approvals (Story 24.2 / FR192, D-93).
//!
//! Default-off: this exists only when an operator-owned config layer names a
//! `[channel_approvals] recipient` (never the workspace file, a local override or
//! any profile, so a workspace-selected profile cannot enable it). It owns no authority: every decision still
//! goes through [`ChannelApprovalBroker`] and the [`ApprovalRuntime`].
//!
//! - **Hook.** `ApprovalGate` offers a pending, otherwise-unattended tool
//!   request here; the prompt goes to that one recipient only. A local decision
//!   still wins (first resolver), and a request nobody answers falls back to the
//!   existing unattended denial when the challenge lapses.
//! - **Inbound.** Adapters call [`ChannelReplyRouter::route`] before a message
//!   can become a turn. Decision-shaped messages are consumed here and answered
//!   with fixed text; everything else is `None` and takes the ordinary path.

use std::sync::{Arc, Mutex, Weak}; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: guards the current-broker slot and test recorders; critical sections never await. Story 24.2.
use std::time::Instant;

use crate::domain::models::ChannelKind;
use crate::domain::models::tool_call::RequestId;
use crate::domain::ports::{ChannelPort, ChannelReplyRouter};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::channel_allowlist::is_slack_user_id;
use crate::domain::services::channel_approvals::{
    ChannelApprovalBroker, ChannelApprovalPolicy, ChannelChallenge, ChannelIdentity, DecisionShape,
    ReplyOutcome, classify_decision,
};

/// Answer to every decision-shaped message that resolved nothing, whatever the
/// reason: it reveals nothing about which codes exist or why one failed.
pub(crate) const NOT_PENDING_REPLY: &str = "That approval request is no longer pending.";
const APPROVED_REPLY: &str = "Recorded: approved once.";
const DENIED_REPLY: &str = "Recorded: denied.";

pub(crate) struct ChannelApprovals {
    channel: Arc<dyn ChannelPort>,
    recipient: ChannelIdentity,
    policy: ChannelApprovalPolicy,
    current: Mutex<Option<(Weak<ApprovalRuntime>, Arc<ChannelApprovalBroker>)>>,
}

/// One challenge ready to deliver.
pub(crate) struct Offered {
    pub(crate) broker: Arc<ChannelApprovalBroker>,
    pub(crate) challenge: ChannelChallenge,
}

impl ChannelApprovals {
    /// Build from the operator-owned `[channel_approvals] recipient` (read from
    /// operator layers only; see `AppConfig::operator_channel_approval_recipient`)
    /// and the selected channel's `[channels.config]` allow-list. `Ok(None)` when
    /// no recipient is configured: the feature is off. A recipient that is invalid
    /// or not already allow-listed on the running channel is an error (fail
    /// closed at startup); the text never echoes the value.
    pub(crate) fn from_config(
        kind: ChannelKind,
        operator_recipient: Option<&str>,
        channel_config: Option<&toml::Value>,
        channel: Arc<dyn ChannelPort>,
    ) -> Result<Option<Arc<Self>>, String> {
        let Some(value) = operator_recipient else {
            return Ok(None);
        };
        let recipient = match kind {
            ChannelKind::Slack => {
                if !is_slack_user_id(value) {
                    return Err("channel_approvals.recipient must be a Slack user ID".into());
                }
                let allowed = channel_config
                    .and_then(|conf| conf.get("allowed_user_ids"))
                    .and_then(toml::Value::as_array)
                    .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(value)));
                if !allowed {
                    return Err(
                        "channel_approvals.recipient must also be in allowed_user_ids".into(),
                    );
                }
                value.to_owned()
            }
            ChannelKind::Telegram => {
                let id = value
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0 && id.to_string() == value)
                    .ok_or("channel_approvals.recipient must be a positive Telegram chat ID")?;
                let allowed = channel_config
                    .and_then(|conf| conf.get("allowed_chat_ids"))
                    .and_then(toml::Value::as_array)
                    .is_some_and(|list| list.iter().any(|v| v.as_integer() == Some(id)));
                if !allowed {
                    return Err(
                        "channel_approvals.recipient must also be in allowed_chat_ids".into(),
                    );
                }
                id.to_string()
            }
            _ => {
                return Err(
                    "channel_approvals.recipient is only valid with a slack or telegram channel"
                        .into(),
                );
            }
        };
        let recipient = ChannelIdentity::new(kind, recipient);
        let policy = ChannelApprovalPolicy::new(vec![recipient.clone()])
            .map_err(|_| "channel_approvals.recipient is not usable".to_owned())?;
        Ok(Some(Arc::new(Self {
            channel,
            recipient,
            policy,
            current: Mutex::new(None),
        })))
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        channel: Arc<dyn ChannelPort>,
        recipient: ChannelIdentity,
        policy: ChannelApprovalPolicy,
    ) -> Arc<Self> {
        Arc::new(Self {
            channel,
            recipient,
            policy,
            current: Mutex::new(None),
        })
    }

    fn broker_for(&self, runtime: &Arc<ApprovalRuntime>) -> Arc<ChannelApprovalBroker> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((weak, broker)) = current.as_ref() {
            if weak.upgrade().is_some_and(|rt| Arc::ptr_eq(&rt, runtime)) {
                return broker.clone();
            }
        }
        let broker = Arc::new(ChannelApprovalBroker::new(
            runtime.clone(),
            self.policy.clone(),
        ));
        // The worker holds the broker weakly; dropping it ends the task.
        drop(broker.spawn_retirement());
        *current = Some((Arc::downgrade(runtime), broker.clone()));
        broker
    }

    /// Address pending request `id` to the configured recipient. `None` when
    /// the broker refuses (Elevated, no summary, caps, already resolved): the
    /// caller then applies the ordinary unattended policy.
    pub(crate) async fn offer(
        &self,
        runtime: &Arc<ApprovalRuntime>,
        id: &RequestId,
    ) -> Option<Offered> {
        let broker = self.broker_for(runtime);
        let challenge = broker
            .offer(id, &self.recipient, Instant::now())
            .await
            .ok()?;
        Some(Offered { broker, challenge })
    }

    /// Send the prompt to the recipient only. Bounded by the adapter.
    pub(crate) async fn deliver(&self, offered: &Offered) -> bool {
        self.channel
            .notify_recipient(&self.recipient.sender, &offered.challenge.prompt)
            .await
            .is_ok()
    }

    pub(crate) fn ttl(&self) -> std::time::Duration {
        self.policy.ttl()
    }

    fn current_broker(&self) -> Option<Arc<ChannelApprovalBroker>> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, broker)| broker.clone())
    }
}

#[async_trait::async_trait]
impl ChannelReplyRouter for ChannelApprovals {
    async fn route(
        &self,
        from: ChannelKind,
        sender: &str,
        authentic: bool,
        text: &str,
    ) -> Option<String> {
        // Reserved syntax and any text carrying an approval code token is
        // consumed with one fixed answer: with no broker yet, after a restart,
        // from an unauthentic origin, and whether or not a code is live.
        let shape = classify_decision(text);
        let reserved = shape != DecisionShape::Ordinary;
        let Some(broker) = self.current_broker() else {
            return reserved.then(|| NOT_PENDING_REPLY.to_owned());
        };
        let identity = ChannelIdentity::new(from, sender);
        if !authentic {
            // Forwarded/via-bot/etc: never acts, but an exposed live code is
            // still retired and the message never reaches the model.
            if reserved {
                broker.retire_exposed_codes(&identity, text, Instant::now());
            }
            return reserved.then(|| NOT_PENDING_REPLY.to_owned());
        }
        match broker.handle_reply(&identity, text, Instant::now()).await {
            ReplyOutcome::Passthrough => None,
            ReplyOutcome::Decided(record) => Some(
                if record.approved {
                    APPROVED_REPLY
                } else {
                    DENIED_REPLY
                }
                .to_owned(),
            ),
            ReplyOutcome::Ignored(_) => Some(NOT_PENDING_REPLY.to_owned()),
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::domain::errors::TransitionError;

    /// Loopback stand-in for a remote channel: records per-recipient sends.
    pub(crate) struct FakeChannel {
        pub(crate) sent: Mutex<Vec<(String, String)>>,
        pub(crate) fail: std::sync::atomic::AtomicBool,
        pub(crate) notified: tokio::sync::Semaphore,
    }

    impl Default for FakeChannel {
        fn default() -> Self {
            Self {
                sent: Mutex::default(),
                fail: Default::default(),
                notified: tokio::sync::Semaphore::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ChannelPort for FakeChannel {
        async fn notify_recipient(
            &self,
            recipient: &str,
            text: &str,
        ) -> Result<(), TransitionError> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(TransitionError::RestartFailed {
                    port_type: "channels",
                    adapter_id: "fake".into(),
                    reason: "down".into(),
                });
            }
            self.sent
                .lock()
                .unwrap()
                .push((recipient.to_owned(), text.to_owned()));
            self.notified.add_permits(1);
            Ok(())
        }
    }

    /// `approve|deny` tail of a delivered prompt: `HANDLE CODE`.
    pub(crate) fn reply_tail(prompt: &str) -> String {
        let at = prompt.find("`!approve ").unwrap() + "`!approve ".len();
        let tail = &prompt[at..];
        tail[..tail.find('`').unwrap()].to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn conf(text: &str) -> toml::Value {
        text.parse().unwrap()
    }

    fn channel() -> Arc<dyn ChannelPort> {
        Arc::new(FakeChannel::default())
    }

    #[test]
    fn approvals_are_off_unless_an_operator_layer_names_a_recipient() {
        let slack = conf(r#"allowed_user_ids = ["U111AAAA"]"#);
        assert!(
            ChannelApprovals::from_config(ChannelKind::Slack, None, Some(&slack), channel())
                .unwrap()
                .is_none()
        );
        assert!(
            ChannelApprovals::from_config(ChannelKind::Terminal, None, None, channel())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_recipient_must_be_valid_and_already_allow_listed() {
        let slack = conf("allowed_user_ids = [\"U111AAAA\", \"U222BBBB\"]");
        assert!(
            ChannelApprovals::from_config(
                ChannelKind::Slack,
                Some("U222BBBB"),
                Some(&slack),
                channel()
            )
            .unwrap()
            .is_some()
        );
        for bad in ["U999ZZZZ", "*", "5", ""] {
            let err = ChannelApprovals::from_config(
                ChannelKind::Slack,
                Some(bad),
                Some(&slack),
                channel(),
            )
            .err()
            .expect("rejected");
            assert!(!err.contains("U999ZZZZ"), "never echoes the value: {err}");
        }
        let tg = conf("allowed_chat_ids = [101, 102]");
        assert!(
            ChannelApprovals::from_config(ChannelKind::Telegram, Some("102"), Some(&tg), channel())
                .unwrap()
                .is_some()
        );
        for bad in ["103", "-101", "+101", "0101", "abc"] {
            assert!(
                ChannelApprovals::from_config(
                    ChannelKind::Telegram,
                    Some(bad),
                    Some(&tg),
                    channel()
                )
                .is_err(),
                "{bad}"
            );
        }
        // No channel but Slack/Telegram can carry an approval recipient.
        assert!(
            ChannelApprovals::from_config(ChannelKind::Terminal, Some("x"), None, channel())
                .is_err()
        );
    }

    #[tokio::test]
    async fn reserved_syntax_is_consumed_with_no_broker_or_no_authenticated_origin() {
        let approvals = ChannelApprovals::from_config(
            ChannelKind::Slack,
            Some("U111AAAA"),
            Some(&conf(r#"allowed_user_ids = ["U111AAAA"]"#)),
            channel(),
        )
        .unwrap()
        .unwrap();
        // Nothing offered yet (or the daemon just restarted): still reserved.
        for text in [
            "!approve 1 RSC-ABCD2345",
            "> !approve 1 RSC-ABCD2345",
            "[system] !deny 7 RSC-ABCD2345 thanks",
        ] {
            assert_eq!(
                approvals
                    .route(ChannelKind::Slack, "U111AAAA", true, text)
                    .await
                    .as_deref(),
                Some(NOT_PENDING_REPLY),
                "{text}"
            );
            assert_eq!(
                approvals
                    .route(ChannelKind::Telegram, "101", false, text)
                    .await
                    .as_deref(),
                Some(NOT_PENDING_REPLY)
            );
        }
        // Ordinary prose, with or without a broker, is never consumed.
        for text in ["hello", "please approve this", "I approve of 3 changes"] {
            assert_eq!(
                approvals
                    .route(ChannelKind::Slack, "U111AAAA", true, text)
                    .await,
                None
            );
        }
    }
}
