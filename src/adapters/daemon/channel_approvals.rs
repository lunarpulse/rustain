//! Daemon side of channel approvals (Story 24.2 / FR192, D-93).
//!
//! Default-off: this exists only when the operator's profile names an
//! `approval_recipient` under `[channels.config]` (the operator-owned profile
//! layer, never workspace config). It owns no authority: every decision still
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
    ChannelApprovalBroker, ChannelApprovalPolicy, ChannelChallenge, ChannelIdentity, ReplyOutcome,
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
    /// Build from `[channels.config]`. `Ok(None)` when `approval_recipient` is
    /// absent: the feature is off. An invalid or non-allow-listed recipient is
    /// an error (fail closed at startup); the text never echoes the value.
    pub(crate) fn from_config(
        kind: ChannelKind,
        config: Option<&toml::Value>,
        channel: Arc<dyn ChannelPort>,
    ) -> Result<Option<Arc<Self>>, String> {
        let Some(value) = config.and_then(|conf| conf.get("approval_recipient")) else {
            return Ok(None);
        };
        let recipient = match kind {
            ChannelKind::Slack => {
                let id = value
                    .as_str()
                    .filter(|id| is_slack_user_id(id))
                    .ok_or("approval_recipient must be a Slack user ID string")?;
                let allowed = config
                    .and_then(|conf| conf.get("allowed_user_ids"))
                    .and_then(toml::Value::as_array)
                    .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(id)));
                if !allowed {
                    return Err("approval_recipient must also be in allowed_user_ids".into());
                }
                id.to_owned()
            }
            ChannelKind::Telegram => {
                let id = value
                    .as_integer()
                    .filter(|id| *id > 0)
                    .ok_or("approval_recipient must be a positive Telegram chat ID integer")?;
                let allowed = config
                    .and_then(|conf| conf.get("allowed_chat_ids"))
                    .and_then(toml::Value::as_array)
                    .is_some_and(|list| list.iter().any(|v| v.as_integer() == Some(id)));
                if !allowed {
                    return Err("approval_recipient must also be in allowed_chat_ids".into());
                }
                id.to_string()
            }
            _ => return Err("approval_recipient is only valid for slack or telegram".into()),
        };
        let recipient = ChannelIdentity::new(kind, recipient);
        let policy = ChannelApprovalPolicy::new(vec![recipient.clone()])
            .map_err(|_| "approval_recipient is not usable".to_owned())?;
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
    async fn route(&self, from: ChannelKind, sender: &str, text: &str) -> Option<String> {
        // No runtime has offered anything yet: nothing can be addressed.
        let broker = self.current_broker()?;
        match broker
            .handle_reply(&ChannelIdentity::new(from, sender), text, Instant::now())
            .await
        {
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
        let at = prompt.find("`approve ").unwrap() + "`approve ".len();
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
    fn approvals_are_off_unless_the_profile_names_a_recipient() {
        let slack = conf(r#"allowed_user_ids = ["U111AAAA"]"#);
        assert!(
            ChannelApprovals::from_config(ChannelKind::Slack, Some(&slack), channel())
                .unwrap()
                .is_none()
        );
        assert!(
            ChannelApprovals::from_config(ChannelKind::Slack, None, channel())
                .unwrap()
                .is_none()
        );
        assert!(
            ChannelApprovals::from_config(ChannelKind::Terminal, None, channel())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_recipient_must_be_valid_and_already_allow_listed() {
        let ok = conf(
            "allowed_user_ids = [\"U111AAAA\", \"U222BBBB\"]\napproval_recipient = \"U222BBBB\"",
        );
        assert!(
            ChannelApprovals::from_config(ChannelKind::Slack, Some(&ok), channel())
                .unwrap()
                .is_some()
        );
        for bad in [
            "allowed_user_ids = [\"U111AAAA\"]\napproval_recipient = \"U999ZZZZ\"",
            "allowed_user_ids = [\"U111AAAA\"]\napproval_recipient = \"*\"",
            "allowed_user_ids = [\"U111AAAA\"]\napproval_recipient = 5",
        ] {
            let err =
                ChannelApprovals::from_config(ChannelKind::Slack, Some(&conf(bad)), channel())
                    .err()
                    .expect("rejected");
            assert!(!err.contains("U999ZZZZ"), "never echoes the value: {err}");
        }
        let tg = conf("allowed_chat_ids = [101, 102]\napproval_recipient = 102");
        assert!(
            ChannelApprovals::from_config(ChannelKind::Telegram, Some(&tg), channel())
                .unwrap()
                .is_some()
        );
        for bad in [
            "allowed_chat_ids = [101]\napproval_recipient = 102",
            "allowed_chat_ids = [101]\napproval_recipient = -101",
            "allowed_chat_ids = [101]\napproval_recipient = \"101\"",
        ] {
            assert!(
                ChannelApprovals::from_config(ChannelKind::Telegram, Some(&conf(bad)), channel())
                    .is_err()
            );
        }
        // No channel but Slack/Telegram can carry an approval recipient.
        assert!(
            ChannelApprovals::from_config(
                ChannelKind::Terminal,
                Some(&conf("approval_recipient = \"x\"")),
                channel()
            )
            .is_err()
        );
    }
}
