use rustain::domain::models::{
    ChatMessage, Conversation, FileContextProvenance, MessageRole, ToolCallInfo, ToolResultInfo,
};
use rustain::domain::services::message_builder::{
    ResolvedCommandContext, ResolvedFileContext, build_api_messages, build_command_context_prefix,
    build_file_context_prefix,
};

fn make_conversation(messages: Vec<ChatMessage>) -> Conversation {
    Conversation {
        id: "test".to_string(),
        title: String::new(),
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

// Covers: FR1 (streaming), FR15 (history rebuild)
#[test]
fn test_build_api_messages_maps_roles() {
    let conv = make_conversation(vec![
        ChatMessage {
            synthetic: false,
            id: rustain::domain::models::generate_conversation_id(),
            role: MessageRole::User,
            content: "hello".to_string(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        },
        ChatMessage {
            synthetic: false,
            id: rustain::domain::models::generate_conversation_id(),
            role: MessageRole::Assistant,
            content: "hi there".to_string(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        },
    ]);

    let messages = build_api_messages(&conv);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].content, "hello");
    assert_eq!(messages[1].role, MessageRole::Assistant);
    assert_eq!(messages[1].content, "hi there");
}

// Covers: FR1 (streaming), FR15 (history rebuild)
#[test]
fn test_build_api_messages_empty_conversation() {
    let conv = make_conversation(vec![]);
    let messages = build_api_messages(&conv);
    assert!(messages.is_empty());
}

#[test]
fn test_build_api_messages_merges_consecutive_user_for_tool_results() {
    // Simulate: plan proposal → tool result → synthetic task turn.
    // Output must NOT have consecutive User messages (violates Anthropic API rule).
    let propose_plan_tc = ToolCallInfo {
        id: "tc-1".to_string(),
        name: "propose_plan".to_string(),
        input: serde_json::json!({"title": "Test", "tasks": [{"title": "Task 1"}]}),
        result: Some(ToolResultInfo {
            content: "Plan proposed for user approval".to_string(),
            is_error: false,
            diff: rustain::domain::models::WriteDiffState::NotAWrite,
            images: Vec::new(),
        }),
        started_at_ms: Some(0),
        completed_at_ms: Some(1000),
        status: Some("✓ Success".to_string()),
        provider_id: None,
    };

    let conv = make_conversation(vec![
        ChatMessage {
            synthetic: false,
            id: rustain::domain::models::generate_conversation_id(),
            role: MessageRole::User,
            content: "Use propose_plan".to_string(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        },
        ChatMessage {
            synthetic: false,
            id: rustain::domain::models::generate_conversation_id(),
            role: MessageRole::Assistant,
            content: "I'll create a plan".to_string(),
            content_blocks: vec![],
            tool_calls: vec![propose_plan_tc],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        },
        ChatMessage {
            synthetic: true,
            id: rustain::domain::models::generate_conversation_id(),
            role: MessageRole::User,
            content: "Now executing task 1".to_string(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        },
    ]);

    let messages = build_api_messages(&conv);

    // Must have exactly 3 messages (not 4): U, A, U
    assert_eq!(
        messages.len(),
        3,
        "Expected 3 messages (U-A-U), got: {:?}",
        messages
            .iter()
            .map(|m| format!("{:?}", m.role))
            .collect::<Vec<_>>()
    );

    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].content, "Use propose_plan");
    assert!(messages[0].tool_results.is_empty());

    assert_eq!(messages[1].role, MessageRole::Assistant);
    assert_eq!(messages[1].content, "I'll create a plan");
    assert_eq!(messages[1].tool_uses.len(), 1);
    assert_eq!(messages[1].tool_uses[0].name, "propose_plan");

    assert_eq!(messages[2].role, MessageRole::User);
    assert_eq!(messages[2].content, "Now executing task 1");
    // The propose_plan tool result must be merged into this message
    assert_eq!(messages[2].tool_results.len(), 1);
    assert_eq!(messages[2].tool_results[0].tool_use_id, "tc-1");
    assert_eq!(
        messages[2].tool_results[0].content,
        "Plan proposed for user approval"
    );
}

// === File context attachment tests (Story 3.2, Task 4) ===

// Covers: AC4 — file context formatting as XML blocks
#[test]
fn test_build_file_context_prefix_single() {
    let files = vec![ResolvedFileContext {
        path: "src/main.rs".to_string(),
        content: "fn main() {}".to_string(),
        provenance: FileContextProvenance::UserProvided,
    }];
    let prefix = build_file_context_prefix(&files);
    assert!(prefix.contains("<file path=\"src/main.rs\">"));
    assert!(prefix.contains("<![CDATA[fn main() {}]]>"));
    assert!(prefix.contains("</file>"));
}

// Covers: AC4 — multiple file mentions produce multiple XML blocks
#[test]
fn test_build_file_context_prefix_multiple() {
    let files = vec![
        ResolvedFileContext {
            path: "src/main.rs".to_string(),
            content: "fn main() {}".to_string(),
            provenance: FileContextProvenance::UserProvided,
        },
        ResolvedFileContext {
            path: "src/lib.rs".to_string(),
            content: "pub mod app;".to_string(),
            provenance: FileContextProvenance::UserProvided,
        },
    ];
    let prefix = build_file_context_prefix(&files);
    assert!(prefix.contains("<file path=\"src/main.rs\">"));
    assert!(prefix.contains("<file path=\"src/lib.rs\">"));
    // Both files present inside CDATA
    assert!(prefix.contains("<![CDATA[fn main() {}]]>"));
    assert!(prefix.contains("<![CDATA[pub mod app;]]>"));
}

// Covers: AC4 — empty file list produces empty string
#[test]
fn test_build_file_context_prefix_empty() {
    let prefix = build_file_context_prefix(&[]);
    assert!(prefix.is_empty());
}

// Covers: AC2 — command context formatting as XML block
#[test]
fn test_build_command_context_prefix() {
    let cmd = ResolvedCommandContext {
        name: "deploy-staging".to_string(),
        content: "# Deploy\nRun deploy script.".to_string(),
    };
    let prefix = build_command_context_prefix(&cmd);
    assert!(prefix.contains("<command name=\"deploy-staging\">"));
    assert!(prefix.contains("<![CDATA[# Deploy\nRun deploy script.]]>"));
    assert!(prefix.contains("</command>"));
}

// Covers: P5 — XML special characters in file path are escaped
#[test]
fn test_build_file_context_prefix_escapes_xml_in_path() {
    let files = vec![ResolvedFileContext {
        path: "dir/file<script>.rs".to_string(),
        content: "fn main() {}".to_string(),
        provenance: FileContextProvenance::UserProvided,
    }];
    let prefix = build_file_context_prefix(&files);
    // Path should be escaped — no raw < in attribute
    assert!(prefix.contains("path=\"dir/file&lt;script&gt;.rs\""));
    assert!(!prefix.contains("path=\"dir/file<script>.rs\""));
}

// Covers: P5 — XML special characters in command name are escaped
#[test]
fn test_build_command_context_prefix_escapes_xml() {
    let cmd = ResolvedCommandContext {
        name: "test\"cmd".to_string(),
        content: "content".to_string(),
    };
    let prefix = build_command_context_prefix(&cmd);
    assert!(prefix.contains("name=\"test&quot;cmd\""));
}

// Covers: P3 fix — CDATA end sequence in content is escaped
#[test]
fn test_build_file_context_cdata_escapes_end_sequence() {
    let files = vec![ResolvedFileContext {
        path: "test.rs".to_string(),
        content: "let x = \"]]>\"; // tricky".to_string(),
        provenance: FileContextProvenance::UserProvided,
    }];
    let prefix = build_file_context_prefix(&files);
    // ]]> inside content must be split to avoid breaking CDATA
    assert!(!prefix.contains("<![CDATA[let x = \"]]>\"; // tricky]]>"));
    assert!(prefix.contains("]]]]><![CDATA[>"));
}

// Covers: P15 / Task 4.6 — file context with real Cargo.toml content
#[test]
fn test_file_context_with_real_content() {
    // Simulate resolving @Cargo.toml by reading actual file content
    let cargo_content =
        std::fs::read_to_string("Cargo.toml").expect("Cargo.toml should exist in project root");

    let files = vec![ResolvedFileContext {
        path: "Cargo.toml".to_string(),
        content: cargo_content.clone(),
        provenance: FileContextProvenance::UserProvided,
    }];
    let prefix = build_file_context_prefix(&files);

    // Verify XML structure wraps the file content in CDATA
    assert!(prefix.contains("<file path=\"Cargo.toml\">"));
    assert!(prefix.contains("</file>"));
    assert!(prefix.contains("<![CDATA["));
    // Verify actual Cargo.toml content is present in the payload
    assert!(prefix.contains("[package]"));
    assert!(prefix.contains("rustain"));
}

// Covers: P15 — multiple file mentions produce correct combined payload
#[test]
fn test_file_context_multiple_mentions_payload() {
    let files = vec![
        ResolvedFileContext {
            path: "src/main.rs".to_string(),
            content: "fn main() { println!(\"hello\"); }".to_string(),
            provenance: FileContextProvenance::UserProvided,
        },
        ResolvedFileContext {
            path: "src/lib.rs".to_string(),
            content: "pub mod domain;".to_string(),
            provenance: FileContextProvenance::UserProvided,
        },
    ];
    let prefix = build_file_context_prefix(&files);

    // Both files present as separate XML blocks with CDATA
    assert!(prefix.contains("<file path=\"src/main.rs\">"));
    assert!(prefix.contains("<file path=\"src/lib.rs\">"));
    assert!(prefix.contains("fn main()"));
    assert!(prefix.contains("pub mod domain;"));
    assert!(prefix.contains("<![CDATA["));

    // Combined with user text, simulates full message payload
    let user_text = "explain @src/main.rs vs @src/lib.rs";
    let full_message = format!("{}{}", prefix, user_text);
    assert!(full_message.contains("<file path=\"src/main.rs\">"));
    assert!(full_message.contains("explain @src/main.rs vs @src/lib.rs"));
}

fn retained_proposal_call(id: &str, result: Option<&str>) -> ToolCallInfo {
    ToolCallInfo {
        id: id.into(),
        name: "propose_team_message".into(),
        input: serde_json::json!({"recipients":["lena-po"],"type":"architecture_update","body":"private retained body"}),
        result: result.map(|content| ToolResultInfo {
            content: content.into(),
            is_error: false,
            diff: rustain::domain::models::WriteDiffState::NotAWrite,
            images: Vec::new(),
        }),
        started_at_ms: None,
        completed_at_ms: None,
        status: None,
        provider_id: None,
    }
}

#[test]
fn retained_proposal_result_precedes_later_assistant_prose() {
    let conversation = make_conversation(vec![
        ChatMessage {
            role: MessageRole::User,
            content: "Propose the message.".into(),
            ..Default::default()
        },
        ChatMessage {
            tool_calls: vec![retained_proposal_call(
                "proposal-call",
                Some("Nothing has been sent."),
            )],
            ..Default::default()
        },
        ChatMessage {
            content: "Waiting for your decision.".into(),
            ..Default::default()
        },
        ChatMessage {
            role: MessageRole::User,
            content: "Continue the conversation.".into(),
            ..Default::default()
        },
    ]);
    let messages = build_api_messages(&conversation);
    let call = messages
        .iter()
        .position(|message| {
            message
                .tool_uses
                .iter()
                .any(|tool| tool.id == "proposal-call")
        })
        .unwrap();
    assert_eq!(
        messages[call + 1].tool_results[0].tool_use_id,
        "proposal-call"
    );
    assert_eq!(
        messages[call + 1].tool_results[0].content,
        "Nothing has been sent."
    );
    assert_eq!(messages[call + 2].content, "Waiting for your decision.");

    #[cfg(feature = "openai")]
    {
        let options = rustain::domain::models::CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "history-contract".into(),
            max_tokens: 128,
            system_prompt: String::new(),
            temperature: None,
            tools: Vec::new(),
        };
        let request =
            rustain::adapters::openai::types::OpenAiRequest::from((messages.as_slice(), &options));
        let call = request
            .messages
            .iter()
            .position(|message| {
                message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|tool| tool.id == "proposal-call"))
            })
            .unwrap();
        assert_eq!(request.messages[call + 1].role, "tool");
        assert_eq!(
            request.messages[call + 1].tool_call_id.as_deref(),
            Some("proposal-call")
        );
        assert_eq!(
            request.messages[call + 2].content,
            "Waiting for your decision."
        );
    }
}

#[test]
fn interrupted_proposal_remains_auditable_without_unmatched_model_calls() {
    for completed_sibling in [false, true] {
        let mut calls = vec![retained_proposal_call("interrupted-call", None)];
        if completed_sibling {
            calls.push(retained_proposal_call(
                "completed-call",
                Some("Completed sibling."),
            ));
        }
        let conversation = make_conversation(vec![
            ChatMessage {
                role: MessageRole::User,
                content: "Original request.".into(),
                ..Default::default()
            },
            ChatMessage {
                tool_calls: calls,
                ..Default::default()
            },
            ChatMessage {
                role: MessageRole::User,
                content: "Retry after the interruption.".into(),
                ..Default::default()
            },
        ]);
        let messages = build_api_messages(&conversation);
        assert!(messages.iter().all(|message| {
            message
                .tool_uses
                .iter()
                .all(|tool| tool.id != "interrupted-call")
        }));
        assert!(
            messages
                .iter()
                .any(|message| message.content == "Retry after the interruption.")
        );
        assert!(
            messages
                .iter()
                .all(|message| message.role != MessageRole::Assistant
                    || !message.content.is_empty()
                    || !message.tool_uses.is_empty()
                    || message.reasoning_content.is_some())
        );
        let completed = messages
            .iter()
            .flat_map(|message| &message.tool_results)
            .find(|result| result.tool_use_id == "completed-call");
        assert_eq!(
            completed.map(|result| result.content.as_str()),
            completed_sibling.then_some("Completed sibling.")
        );
        assert_eq!(
            conversation.messages[1].tool_calls[0].input["body"],
            "private retained body"
        );
        assert!(conversation.messages[1].tool_calls[0].result.is_none());
    }
}
