use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::domain::models::{Conversation, MessageRole};

/// Trait for plan-mode reminder injection.
pub trait PlanModeInjector: Send + Sync {
    /// Called before each turn when Plan mode is active.
    /// Returns `Some(reminder)` when a reminder should be injected into the next user message.
    ///
    /// `existing_plan` is the plan file's text when the file exists (empty when it cannot be
    /// read) and `None` when it does not. The caller reads it, and only when
    /// [`reentry_pending`](Self::reentry_pending) is true.
    fn pre_turn(
        &self,
        conv: &Conversation,
        plan_file: &Path,
        existing_plan: Option<&str>,
    ) -> Option<String>;

    /// Whether the re-entry reminder can still fire for this activation, so the caller
    /// need not look for the plan file otherwise.
    fn reentry_pending(&self) -> bool;

    /// Reset the re-entry flag so that the next `pre_turn` will fire the re-entry reminder
    /// if the plan file already exists.
    fn reset_reentry(&self);

    /// The plan file the last reminder of `conversation` named: the one its model knows. Most
    /// turns carry no reminder, and the host's current plan file may belong to another tab.
    fn told(&self, conversation: &str) -> Option<PathBuf>;

    /// A turn of `conversation` runs without a plan file to write: its next Plan-mode turn is
    /// told of the mode and the plan file again.
    fn forget(&self, conversation: &str);
}

/// Shared, path-free plan-mode nudge for headless `--dry-run` (Story 13.1c, O7).
/// Single source of truth: shares the core posture instruction with the TUI
/// `DefaultPlanInjector::full_reminder` but without path coupling.
pub fn dry_run_reminder() -> &'static str {
    "You are in plan mode (dry-run). Propose a structured plan via the `propose_plan` tool. \
     Do not attempt to modify state — all state-mutating tools will be denied. \
     Use `propose_plan` to describe what you would do, then call `exit_plan_mode` when complete."
}

/// Default implementation of `PlanModeInjector`.
///
/// Reminder cadence (validated against Kimi CLI behavior):
/// - The conversation's first Plan-mode turn, wherever in the conversation Plan mode starts:
///   full reminder with plan-mode envelope. It is repeated until an assistant reply follows,
///   because the request that carried it may have failed.
/// - Every `reminder_every_n_turns` assistant turns: sparse one-line reminder.
/// - All other turns: `None` (no injection).
/// - Re-entry: once per Plan-mode activation, if the plan file already exists,
///   a re-entry reminder containing the current plan contents is injected.
///
/// The reminder travels to the LLM via `Message.context_prefix`; it is **never**
/// appended to `ChatMessage.content` (which is what the TUI renders and exports).
/// This separation is the core invariant — break it and Plan mode becomes a leaky
/// abstraction.
///
/// The tool schema visible to the model is **never mutated** by this injector.
/// Mode-aware gating happens at the PermissionChain layer, not by adding/removing
/// tools from the toolset.
pub struct DefaultPlanInjector {
    /// How many assistant turns between sparse reminders.
    pub reminder_every_n_turns: u32,
    /// Whether the re-entry reminder has already fired for this activation.
    reentry_fired: AtomicBool,
    /// What each conversation's model was last told.
    told: Mutex<HashMap<String, Told>>,
}

struct Told {
    plan_file: PathBuf,
    /// The conversation's assistant turns at that time.
    assistant_turns: usize,
}

impl DefaultPlanInjector {
    pub fn new() -> Self {
        Self {
            reminder_every_n_turns: 5,
            reentry_fired: AtomicBool::new(false),
            told: Mutex::default(),
        }
    }

    pub fn with_cadence(reminder_every_n_turns: u32) -> Self {
        Self {
            reminder_every_n_turns,
            reentry_fired: AtomicBool::new(false),
            told: Mutex::default(),
        }
    }

    fn full_reminder(&self, plan_file: &Path) -> String {
        format!(
            "Plan mode is active. You MUST NOT make any edits (with the exception of the plan file at {}), run non-readonly tools, or otherwise make changes to the system. Write your plan to the file, then call `exit_plan_mode` when complete.",
            plan_file.display()
        )
    }

    fn sparse_reminder(&self, plan_file: &Path) -> String {
        format!(
            "Reminder: Plan mode is still active. Plan file: {}. Call exit_plan_mode when complete.",
            plan_file.display()
        )
    }

    fn reminder(
        &self,
        conv: &Conversation,
        assistant_turns: usize,
        plan_file: &Path,
        existing_plan: Option<&str>,
    ) -> Option<String> {
        // Re-entry: a plan exists AND we haven't fired re-entry this activation.
        if let Some(contents) = existing_plan
            && !self.reentry_fired.swap(true, Ordering::SeqCst)
        {
            return Some(format!(
                "<plan-mode-reentry>\nResuming Plan mode. Existing plan at {}:\n\n{}\n</plan-mode-reentry>",
                plan_file.display(),
                contents,
            ));
        }

        let heard = self
            .told
            .lock()
            .unwrap()
            .get(&conv.id)
            .is_some_and(|told| told.assistant_turns < assistant_turns);
        if !heard {
            return Some(format!(
                "<plan-mode>\n{}\n</plan-mode>",
                self.full_reminder(plan_file)
            ));
        }
        (assistant_turns as u32)
            .is_multiple_of(self.reminder_every_n_turns)
            .then(|| {
                format!(
                    "<plan-mode-reminder>\n{}\n</plan-mode-reminder>",
                    self.sparse_reminder(plan_file)
                )
            })
    }
}

impl Default for DefaultPlanInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanModeInjector for DefaultPlanInjector {
    fn pre_turn(
        &self,
        conv: &Conversation,
        plan_file: &Path,
        existing_plan: Option<&str>,
    ) -> Option<String> {
        let assistant_turns = conv
            .messages
            .iter()
            .filter(|m| !m.is_ephemeral_display() && m.role == MessageRole::Assistant)
            .count();
        let reminder = self.reminder(conv, assistant_turns, plan_file, existing_plan)?;
        self.told.lock().unwrap().insert(
            conv.id.clone(),
            Told {
                plan_file: plan_file.to_path_buf(),
                assistant_turns,
            },
        );
        Some(reminder)
    }

    fn reentry_pending(&self) -> bool {
        !self.reentry_fired.load(Ordering::SeqCst)
    }

    fn reset_reentry(&self) {
        self.reentry_fired.store(false, Ordering::SeqCst);
    }

    fn told(&self, conversation: &str) -> Option<PathBuf> {
        let told = self.told.lock().unwrap();
        told.get(conversation).map(|told| told.plan_file.clone())
    }

    fn forget(&self, conversation: &str) {
        self.told.lock().unwrap().remove(conversation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{ChatMessage, Conversation, MessageRole};

    fn make_conv(assistant_turns: usize) -> Conversation {
        let mut messages = vec![];
        for _ in 0..assistant_turns {
            messages.push(ChatMessage {
                id: "a".to_string(),
                role: MessageRole::Assistant,
                content: "hi".to_string(),
                content_blocks: vec![],
                tool_calls: vec![],
                created_at: 0,
                token_count: None,
                stop_reason: None,
                synthetic: false,
                images: vec![],
                origin: crate::domain::models::ChannelKind::Terminal,
                authorship: crate::domain::models::Authorship::HumanWritten,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
                retracted_at_ms: None,
                history_source: Default::default(),
            });
        }
        Conversation {
            id: "c1".to_string(),
            title: "t".to_string(),
            messages,
            turns: Vec::new(),
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: std::collections::HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        }
    }

    fn plan_file() -> std::path::PathBuf {
        std::path::PathBuf::from("/plans/plan.md")
    }

    #[test]
    fn ephemeral_assistant_rows_do_not_advance_reminder_cadence() {
        let injector = DefaultPlanInjector::new();
        let mut conv = make_conv(0);
        conv.messages.push(ChatMessage {
            content_blocks: vec![crate::domain::models::ContentBlockType::EphemeralDisplay],
            ..Default::default()
        });
        let reminder = injector.pre_turn(&conv, &plan_file(), None).unwrap();
        assert!(reminder.contains("<plan-mode>"));
    }

    #[test]
    fn turn_0_returns_full_reminder() {
        let injector = DefaultPlanInjector::new();
        let conv = make_conv(0);
        let r = injector.pre_turn(&conv, &plan_file(), None).unwrap();
        assert!(r.contains("<plan-mode>"));
        assert!(r.contains("Plan mode is active"));
        assert!(r.contains(&plan_file().display().to_string()));
    }

    /// An injector whose reminder the conversation's model got before its first reply.
    fn told_at_the_start() -> DefaultPlanInjector {
        let injector = DefaultPlanInjector::new();
        injector.pre_turn(&make_conv(0), &plan_file(), None);
        injector
    }

    #[test]
    fn turn_5_returns_sparse_reminder() {
        let injector = told_at_the_start();
        let conv = make_conv(5);
        let r = injector.pre_turn(&conv, &plan_file(), None).unwrap();
        assert!(r.contains("<plan-mode-reminder>"));
        assert!(r.contains("Reminder: Plan mode is still active"));
    }

    #[test]
    fn turn_3_returns_none() {
        let injector = told_at_the_start();
        let conv = make_conv(3);
        assert!(injector.pre_turn(&conv, &plan_file(), None).is_none());
    }

    #[test]
    fn entering_mid_conversation_gives_the_full_reminder_until_a_reply_follows() {
        for turns in 1..=6 {
            let injector = DefaultPlanInjector::new();
            let remind = |turns| injector.pre_turn(&make_conv(turns), &plan_file(), None);
            // The second one: no reply followed, so the first request may have failed.
            for _ in 0..2 {
                let r = remind(turns).unwrap();
                assert!(r.starts_with("<plan-mode>"), "{turns} turns: {r}");
                assert!(r.contains("/plans/plan.md"), "{turns} turns: {r}");
            }
            assert_eq!(remind(turns + 1).is_some(), (turns + 1) % 5 == 0);
        }
    }

    #[test]
    fn a_turn_outside_plan_mode_makes_the_next_entry_a_new_one() {
        let injector = told_at_the_start();
        injector.forget("another conversation");
        assert!(
            injector
                .pre_turn(&make_conv(1), &plan_file(), None)
                .is_none()
        );
        injector.forget("c1");
        assert_eq!(injector.told("c1"), None);
        let r = injector
            .pre_turn(&make_conv(2), &plan_file(), None)
            .unwrap();
        assert!(r.starts_with("<plan-mode>"), "{r}");
    }

    #[test]
    fn reentry_fires_when_a_plan_exists() {
        let injector = DefaultPlanInjector::new();
        let conv = make_conv(3); // normally no reminder at turn 3
        let r = injector
            .pre_turn(&conv, &plan_file(), Some("existing plan"))
            .unwrap();
        assert!(r.contains("<plan-mode-reentry>"));
        assert!(r.contains("existing plan"));
    }

    #[test]
    fn reentry_fires_only_once() {
        let injector = told_at_the_start();
        let conv = make_conv(3);
        assert!(injector.reentry_pending());
        assert!(
            injector
                .pre_turn(&conv, &plan_file(), Some("existing plan"))
                .is_some()
        );
        assert!(!injector.reentry_pending());
        // The next turn follows the normal cadence (turn 4 -> None).
        assert!(
            injector
                .pre_turn(&make_conv(4), &plan_file(), Some("existing plan"))
                .is_none()
        );
    }

    #[test]
    fn a_missing_plan_leaves_reentry_pending() {
        let injector = told_at_the_start();
        let conv = make_conv(3);
        assert!(injector.pre_turn(&conv, &plan_file(), None).is_none());
        assert!(injector.reentry_pending());
        assert!(
            injector
                .pre_turn(&conv, &plan_file(), Some("late plan"))
                .is_some()
        );
    }

    #[test]
    fn told_is_the_path_the_conversations_own_model_was_given() {
        let injector = DefaultPlanInjector::new();
        let other = Path::new("/plans/other.md");
        let mut conv = make_conv(0);
        assert_eq!(injector.told(&conv.id), None);
        injector.pre_turn(&conv, &plan_file(), None).unwrap();
        // Another tab enters Plan mode: the host's plan file is now the other tab's. This
        // conversation's next turn is off the cadence, so its model hears nothing of it.
        conv.messages = make_conv(1).messages;
        assert!(injector.pre_turn(&conv, other, None).is_none());
        assert_eq!(injector.told(&conv.id), Some(plan_file()));
        assert_eq!(injector.told("another conversation"), None);
        // Once a reminder names the other file, that is the one the model knows.
        conv.messages = make_conv(5).messages;
        injector.pre_turn(&conv, other, None).unwrap();
        assert_eq!(injector.told(&conv.id).as_deref(), Some(other));
    }

    #[test]
    fn reset_reentry_allows_second_firing() {
        let injector = DefaultPlanInjector::new();
        let conv = make_conv(3);
        assert!(injector.pre_turn(&conv, &plan_file(), Some("p")).is_some());
        injector.reset_reentry();
        assert!(injector.reentry_pending());
        assert!(injector.pre_turn(&conv, &plan_file(), Some("p")).is_some());
    }
}
