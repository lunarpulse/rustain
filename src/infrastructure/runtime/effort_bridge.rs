//! The effect shell of the effort experience (Story 22.2): the one place that
//! writes `Conversation.effort`, keeps the tab copy in step and saves it, so the
//! event loop carries a single call per entry point.

use std::sync::Arc;

use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::handlers::effort as handler;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::reasoning::Reasoning;
use crate::domain::models::tab::TabManager;
use crate::domain::models::{AppConfig, Conversation, SessionManager, StreamingState};
use crate::domain::ports::{ProviderInfoPort, StoragePort};
use crate::domain::services::turn_queue::TurnQueue;

const SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Everything an effort entry point reads or writes.
pub struct EffortHost<'a> {
    pub state: &'a mut TuiState,
    pub info: &'a dyn ProviderInfoPort,
    pub config: &'a AppConfig,
    pub conversation: &'a mut Conversation,
    pub streaming: &'a StreamingState,
    pub tab_manager: &'a mut TabManager,
    pub session_manager: &'a SessionManager,
    pub turn_queue: &'a TurnQueue,
    pub storage: &'a Arc<dyn StoragePort>,
    pub pending_save: &'a mut Option<tokio::task::JoinHandle<()>>,
}

impl EffortHost<'_> {
    /// Run one effort action.
    pub async fn run(mut self, action: InputAction) {
        match action {
            InputAction::CycleEffort => {
                match handler::next_in_cycle(self.state, self.info, self.config, self.conversation)
                {
                    Ok(value) => self.set(value).await,
                    Err(message) => handler::refuse(self.state, message),
                }
            }
            InputAction::SetEffort(value) => self.set(value).await,
            _ => {}
        }
    }

    /// `/effort`: no argument opens the panel, a value sets it.
    pub async fn command(mut self, args: Option<&str>) {
        match args.map(str::trim).filter(|args| !args.is_empty()) {
            None => self.open_panel(),
            Some(args) if args.eq_ignore_ascii_case("forget") => {
                handler::forget_learned(self.state, self.info, self.config)
            }
            Some(args) => match handler::parse_argument(args) {
                Some(value) => self.set(value).await,
                None => handler::refuse_value(self.state),
            },
        }
    }

    fn open_panel(&mut self) {
        handler::open_panel(
            self.state,
            self.info,
            self.config,
            self.conversation,
            self.streaming.is_streaming,
        );
    }

    async fn set(&mut self, value: Reasoning) {
        if handler::requested(self.conversation, self.config) == value
            && self.conversation.effort.is_some()
        {
            handler::refuse(
                self.state,
                format!(
                    "Effort is already {}.",
                    crate::adapters::tui::effort::name(value)
                ),
            );
            return;
        }
        self.conversation.effort = Some(value);
        handler::announce(
            self.state,
            self.info,
            self.config,
            self.conversation,
            self.streaming.is_streaming,
        );
        super::event_loop::save_active_tab(
            self.tab_manager,
            self.conversation,
            self.streaming,
            self.session_manager,
            self.state,
            self.turn_queue,
        );
        // A conversation with no messages has no file yet; its first save carries the value.
        if self.conversation.messages.is_empty() {
            return;
        }
        if let Some(previous) = self.pending_save.take() {
            let _ = previous.await;
        }
        let storage = self.storage.clone();
        let saved = self.conversation.capture();
        *self.pending_save = Some(tokio::spawn(async move {
            match tokio::time::timeout(SAVE_TIMEOUT, storage.save_conversation(&saved)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::error!("Failed to persist the effort: {error}"),
                Err(_) => tracing::warn!("Background task 'effort_save' timed out"),
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::filesystem::FileSystemStorage;
    use crate::domain::models::reasoning::Effort;
    use crate::domain::services::turn_reasoning::test_support::{ScriptedInfo, provider};

    struct World {
        state: TuiState,
        info: ScriptedInfo,
        config: AppConfig,
        conversation: Conversation,
        streaming: StreamingState,
        tabs: TabManager,
        session: SessionManager,
        queue: TurnQueue,
        storage: Arc<dyn StoragePort>,
        pending: Option<tokio::task::JoinHandle<()>>,
        dir: tempfile::TempDir,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().expect("tempdir");
        let tabs = TabManager::new(Default::default());
        let conversation = tabs.active_tab().conversation.clone();
        World {
            state: TuiState::new(80, 24),
            info: ScriptedInfo {
                provider: provider("prov", "m", None, None),
            },
            config: AppConfig {
                model: "m".into(),
                ..AppConfig::default()
            },
            conversation,
            streaming: StreamingState::default(),
            tabs,
            session: SessionManager::new(Default::default()),
            queue: TurnQueue::default(),
            storage: Arc::new(FileSystemStorage::new(dir.path().join("sessions"))),
            pending: None,
            dir,
        }
    }

    impl World {
        fn host(&mut self) -> EffortHost<'_> {
            EffortHost {
                state: &mut self.state,
                info: &self.info,
                config: &self.config,
                conversation: &mut self.conversation,
                streaming: &self.streaming,
                tab_manager: &mut self.tabs,
                session_manager: &self.session,
                turn_queue: &self.queue,
                storage: &self.storage,
                pending_save: &mut self.pending,
            }
        }

        fn notices(&self) -> Vec<String> {
            self.state
                .notifications
                .records()
                .map(|record| record.message.clone())
                .collect()
        }
    }

    #[tokio::test]
    async fn story22_2_a_cycle_writes_the_conversation_and_its_tab_and_posts_one_notice() {
        let mut world = world();
        world.host().run(InputAction::CycleEffort).await;
        let low = Some(Reasoning::Effort(Effort::Low));
        assert_eq!(world.conversation.effort, low);
        assert_eq!(
            world.tabs.active_tab().conversation.effort,
            low,
            "the tab copy follows"
        );
        let notices = world.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        // A model rustain knows nothing about: the request is sent as asked, unverified.
        assert_eq!(notices[0], "Effort: low, unverified; next turn.");
    }

    #[tokio::test]
    async fn story22_2_setting_the_value_already_in_force_changes_and_saves_nothing() {
        let mut world = world();
        let medium = Reasoning::Effort(Effort::Medium);
        world.host().run(InputAction::SetEffort(medium)).await;
        world.host().run(InputAction::SetEffort(medium)).await;
        let notices = world.notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert_eq!(notices[1], "Effort is already medium.");
        assert_eq!(world.conversation.effort, Some(medium));
    }

    #[tokio::test]
    async fn story22_2_a_typed_value_is_enum_only_and_a_bad_one_changes_nothing() {
        let mut world = world();
        world.host().command(Some(" HIGH ")).await;
        assert_eq!(
            world.conversation.effort,
            Some(Reasoning::Effort(Effort::High))
        );
        world.host().command(Some("ludicrous")).await;
        assert_eq!(
            world.conversation.effort,
            Some(Reasoning::Effort(Effort::High))
        );
        let notices = world.notices();
        assert!(
            notices.last().expect("notice").contains("Valid values"),
            "{notices:?}"
        );
        // A bare `/effort` opens the panel.
        world.host().command(None).await;
        assert!(crate::adapters::tui::presentation::is_open(
            &world.state,
            crate::adapters::tui::presentation::Surface::EffortPanel
        ));
    }

    #[tokio::test]
    async fn story22_2_a_conversation_with_messages_is_saved_with_its_effort() {
        let mut world = world();
        world.conversation.id = "saved".into();
        world
            .conversation
            .messages
            .push(crate::domain::models::ChatMessage {
                id: "m1".into(),
                content: "hello".into(),
                ..Default::default()
            });
        world
            .host()
            .run(InputAction::SetEffort(Reasoning::Off))
            .await;
        if let Some(save) = world.pending.take() {
            save.await.expect("save task");
        }
        let loaded = world
            .storage
            .load_conversation("saved")
            .await
            .expect("load")
            .expect("saved");
        assert_eq!(loaded.effort, Some(Reasoning::Off));
        drop(world.dir);
    }

    /// A provider that holds one learned fact about `m` until it is forgotten.
    struct Forgetful {
        held: std::sync::atomic::AtomicBool,
        asked: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::domain::ports::StreamingProvider for Forgetful {
        async fn stream_completion(
            &self,
            _: Vec<crate::domain::models::Message>,
            _: crate::domain::models::CompletionOptions,
        ) -> Result<
            futures::stream::BoxStream<'static, crate::domain::models::StreamChunk>,
            crate::domain::errors::ProviderError,
        > {
            unreachable!()
        }
        async fn abort(&self) -> Result<(), crate::domain::errors::ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            "prov".into()
        }
        fn forget_learned_effort(&self, model: &str) -> bool {
            self.asked.lock().push(model.to_owned());
            self.held.swap(false, std::sync::atomic::Ordering::SeqCst)
        }
        fn list_models(&self) -> Vec<crate::domain::models::provider::ModelDescriptor> {
            vec![]
        }
        async fn health_check(&self) -> Result<(), crate::domain::errors::ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(
            &self,
        ) -> Result<crate::domain::ports::ProbeOutcome, crate::domain::errors::ProviderError>
        {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn story22_4_effort_forget_asks_the_active_provider_and_says_what_it_did() {
        let mut world = world();
        let provider = Arc::new(Forgetful {
            held: true.into(),
            asked: Default::default(),
        });
        world.info = ScriptedInfo {
            provider: provider.clone(),
        };
        world.host().command(Some("forget")).await;
        world.host().command(Some(" FORGET ")).await;
        let notices = world.notices();
        assert!(
            notices
                .iter()
                .any(|n| n == "Forgot what was learned about this model's effort."),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n == "Nothing was learned about this model's effort."),
            "{notices:?}"
        );
        assert_eq!(
            *provider.asked.lock(),
            ["m", "m"],
            "the next turn's model, each time"
        );
        assert_eq!(world.conversation.effort, None, "forget sets no effort");
    }
}
