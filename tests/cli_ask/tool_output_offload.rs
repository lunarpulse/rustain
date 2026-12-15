//! Epic 23 R5 (story 23.3, hook-independent slice): tool-output offload through the real
//! `ask` turn over a real `FileSystemStorage`.
//!
//! Every test runs the production path: `run_ask_core` → `run_turn_recorded` →
//! `ToolScheduler` → the tools adapter's `publish_result` → the session store, then the
//! saved conversation, a fresh store instance (restart) and the model-facing
//! `ReadToolOutput` tool. The provider is an offline script that records each request.
//! The hook phases of 23.2 are not involved: results publish through the current path.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::stream;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{NoOpApprovalPersistence, NoOpSecurity, NoOpUsageLedger};
use rustain::adapters::toolset_adapter::ToolSetAdapter;
use rustain::domain::errors::ToolError;
use rustain::domain::models::tool_output::{
    EXCERPT_MARK, OffloadReadError, OffloadRequest, READ_TOOL_NAME, excerpt, handles_in,
    read_tool_definition,
};
use rustain::domain::models::{
    CompletionOptions, Message, ProvenanceTag, StopReason, StreamChunk, ToolCallRequest,
    ToolDefinition, ToolInvocation, ToolResult, ToolResultMessage,
};
use rustain::domain::ports::{StoragePort, StreamingProvider, ToolSetPort};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::tool_output_offload;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::composition::CliCore;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::d24_session_store::{seeded, tree};
use super::{default_config, make_opts};

const LIMIT: usize = 2048;
/// Matches the credential screen; placed before and after the excerpt boundary below.
const SECRET: &str = "AKIAABCDEFGHIJKLMNOP";

// ── Controlled results ───────────────────────────────────────────────────────

/// Exactly `LIMIT` bytes of multibyte text.
fn exact() -> String {
    "é".repeat(LIMIT / 2)
}
/// Exactly `LIMIT + 1` bytes.
fn plus_one() -> String {
    format!("{}a", exact())
}
/// Several read pages of mixed-width text.
fn big() -> String {
    format!("{}TAIL-MARKER-ZZZ", "aé€😀 line\n".repeat(3000))
}

enum Fixture {
    Output(String),
    ErrorFlag(String),
    Fails(String),
    WithImage(String),
}

/// Real publication and read-back wiring around fixed tool results, so a test controls the
/// exact bytes a permitted tool returns.
struct FixtureTools {
    storage: Arc<dyn StoragePort>,
    outputs: HashMap<&'static str, Fixture>,
}

#[async_trait]
impl ToolSetPort for FixtureTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "Read".into(),
                description: "fixture".into(),
                input_schema: serde_json::json!({"type": "object"}),
                parallel_safe: true,
            },
            read_tool_definition(),
        ]
    }

    async fn execute(
        &self,
        tool_name: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::NotFound(tool_name.into()))
    }

    async fn execute_invocation(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        input: serde_json::Value,
        _cancel: CancellationToken,
        _progress: Option<
            tokio::sync::mpsc::UnboundedSender<rustain::domain::events::ToolProgressEvent>,
        >,
        invocation: &ToolInvocation<'_>,
    ) -> Result<ToolResult, ToolError> {
        if tool_name == READ_TOOL_NAME {
            return tool_output_offload::read(
                self.storage.as_ref(),
                invocation.conversation_id,
                tool_use_id,
                &input,
            )
            .await;
        }
        let key = input["file_path"].as_str().expect("fixture key");
        let result = |content: &String, is_error| ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.clone(),
            is_error,
            images: Vec::new(),
        };
        match &self.outputs[key] {
            Fixture::Output(text) => Ok(result(text, false)),
            Fixture::ErrorFlag(text) => Ok(result(text, true)),
            Fixture::Fails(text) => Err(ToolError::ExecutionFailed(text.clone())),
            Fixture::WithImage(text) => Ok(ToolResult {
                images: vec![rustain::domain::models::ImageAttachment {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                }],
                ..result(text, false)
            }),
        }
    }

    async fn publish_result(
        &self,
        request: &ToolCallRequest,
        invocation: &ToolInvocation<'_>,
        provenance: ProvenanceTag,
        cancel: &CancellationToken,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        tool_output_offload::publish(
            self.storage.as_ref(),
            invocation.conversation_id,
            request,
            provenance,
            cancel,
            result,
        )
        .await
    }
}

fn fixture_tools(storage: &Arc<FileSystemStorage>) -> Arc<dyn ToolSetPort> {
    let outputs = HashMap::from([
        ("exact", Fixture::Output(exact())),
        ("plus1", Fixture::Output(plus_one())),
        ("big", Fixture::Output(big())),
        ("small", Fixture::Output("tiny".into())),
        ("errflag", Fixture::ErrorFlag(plus_one())),
        ("fails", Fixture::Fails(big())),
        (
            "secret_head",
            Fixture::Output(format!("{SECRET}{}", "h".repeat(3000))),
        ),
        (
            "secret_tail",
            Fixture::Output(format!("{}{SECRET}", "t".repeat(3000))),
        ),
        ("image", Fixture::WithImage(plus_one())),
    ]);
    Arc::new(FixtureTools {
        storage: storage.clone(),
        outputs,
    })
}

// ── Offline provider and harness ─────────────────────────────────────────────

type ScriptStep = Box<dyn Fn(usize, &[Message]) -> Vec<StreamChunk> + Send + Sync>;

struct Script {
    step: ScriptStep,
    seen: Mutex<Vec<Vec<Message>>>,
    calls: AtomicUsize,
}

#[async_trait]
impl StreamingProvider for Script {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<
        futures::stream::BoxStream<'static, StreamChunk>,
        rustain::domain::errors::ProviderError,
    > {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let chunks = (self.step)(n, &messages);
        self.seen.lock().unwrap().push(messages);
        Ok(Box::pin(stream::iter(chunks)))
    }
    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "mock-offload".into()
    }
    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

fn script(
    step: impl Fn(usize, &[Message]) -> Vec<StreamChunk> + Send + Sync + 'static,
) -> Arc<Script> {
    Arc::new(Script {
        step: Box::new(step),
        seen: Mutex::new(Vec::new()),
        calls: AtomicUsize::new(0),
    })
}

fn tool_uses(calls: &[(&str, &str, serde_json::Value)]) -> Vec<StreamChunk> {
    let mut chunks: Vec<StreamChunk> = calls
        .iter()
        .map(|(id, name, input)| StreamChunk::ToolUse {
            id: (*id).into(),
            name: (*name).into(),
            input: input.clone(),
        })
        .collect();
    chunks.push(StreamChunk::TurnComplete {
        stop_reason: StopReason::ToolUse,
        explicit_terminal: true,
    });
    chunks
}

fn done() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Text {
            content: "done".into(),
            parent_tool_use_id: None,
        },
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
    ]
}

/// The last tool-result message of one provider request.
fn results(request: &[Message]) -> Vec<ToolResultMessage> {
    request
        .iter()
        .rev()
        .find(|m| !m.tool_results.is_empty())
        .map(|m| m.tool_results.clone())
        .unwrap_or_default()
}

/// The value after `next_offset` in a page header, if the page is not the last.
fn next_offset(header: &str) -> Option<u64> {
    header
        .split("next_offset ")
        .nth(1)?
        .split(';')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// A model that reads `reference` page by page until the output ends, collecting the bytes.
fn page_reader(reference: String, rebuilt: Arc<Mutex<String>>) -> Arc<Script> {
    script(move |n, request| {
        let offset = if n == 0 {
            Some(0)
        } else {
            let last = results(request).remove(0).content;
            let (header, text) = last.split_once('\n').expect("a page header");
            rebuilt.lock().unwrap().push_str(text);
            next_offset(header)
        };
        match offset {
            Some(offset) => tool_uses(&[(
                &format!("read-{n}"),
                READ_TOOL_NAME,
                serde_json::json!({"reference": reference, "offset": offset}),
            )]),
            None => done(),
        }
    })
}

fn sessions(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join(".claude").join("sessions")
}

fn offload_store(dir: &TempDir, limit: usize) -> Arc<FileSystemStorage> {
    Arc::new(
        FileSystemStorage::with_workspace_root(sessions(dir), dir.path().to_path_buf())
            .with_tool_output_offload_unverified(limit)
            .unwrap(),
    )
}

async fn ask(
    provider: Arc<Script>,
    storage: &Arc<FileSystemStorage>,
    tools: Arc<dyn ToolSetPort>,
    session: &str,
    workspace: &Path,
) -> (ExitCode, String) {
    ask_with(provider, storage, tools, session, workspace, false).await
}

async fn ask_with(
    provider: Arc<Script>,
    storage: &Arc<FileSystemStorage>,
    tools: Arc<dyn ToolSetPort>,
    session: &str,
    workspace: &Path,
    dry_run: bool,
) -> (ExitCode, String) {
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let security: Arc<dyn rustain::domain::ports::SecurityPort> = Arc::new(NoOpSecurity);
    let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
    let tool_scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval.clone(), 16);
    let core = CliCore {
        provider: provider.clone(),
        security,
        tools,
        tool_scheduler,
        approval,
        storage: storage.clone(),
        event_tx,
        event_rx,
        ledger: Arc::new(NoOpUsageLedger),
        persona: Arc::new(rustain::adapters::noop::NoOpPersona),
    };
    let mut opts = make_opts("go");
    opts.session_id = Some(session.into());
    opts.dry_run = dry_run;
    let config = default_config();
    let (mut out, mut err) = (Cursor::new(Vec::new()), Cursor::new(Vec::new()));
    let exit = rustain::adapters::cli::ask::run_ask_core(
        provider, core, opts, &config, workspace, &mut out, &mut err,
    )
    .await;
    (exit, String::from_utf8(err.into_inner()).unwrap())
}

/// The producing batch: one call per fixture key, ids `t-<key>`.
fn producer(keys: &'static [&'static str]) -> Arc<Script> {
    script(move |n, _| {
        if n == 0 {
            let calls: Vec<_> = keys
                .iter()
                .map(|key| {
                    (
                        format!("t-{key}"),
                        "Read",
                        serde_json::json!({ "file_path": key }),
                    )
                })
                .collect();
            let borrowed: Vec<_> = calls
                .iter()
                .map(|(id, name, v)| (id.as_str(), *name, v.clone()))
                .collect();
            tool_uses(&borrowed)
        } else {
            done()
        }
    })
}

fn receipts(dir: &TempDir) -> usize {
    tree(&sessions(dir))
        .iter()
        .filter(|(path, _)| path.ends_with(".receipt"))
        .count()
}

// ── AC1, AC2: threshold, one result across restart, bounded pages ───────────

#[tokio::test]
async fn the_limit_and_one_byte_over_split_inline_from_excerpt_and_survive_a_restart() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-1").await;
    let provider = producer(&["exact", "plus1", "big", "small"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-1",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");

    // Live: the next request pairs each call, in request order.
    let live = results(&provider.seen.lock().unwrap()[1]);
    let ids: Vec<_> = live.iter().map(|r| r.tool_use_id.as_str()).collect();
    assert_eq!(ids, ["t-exact", "t-plus1", "t-big", "t-small"]);
    assert_eq!(
        live[0].content,
        exact(),
        "exactly T bytes stays byte-for-byte inline"
    );
    assert_eq!(live[3].content, "tiny");
    let plus1_ref = handles_in(&live[1].content).remove(0);
    let big_ref = handles_in(&live[2].content).remove(0);
    assert_eq!(live[1].content, excerpt(&plus_one(), &plus1_ref, LIMIT));
    assert_eq!(live[2].content, excerpt(&big(), &big_ref, LIMIT));
    assert!(
        live[1].content.len() < plus_one().len(),
        "bounded, never the whole body"
    );
    assert!(live.iter().all(|r| !r.is_error));

    // Saved: the same excerpt, and no full oversized body anywhere in accepted history.
    let saved = store.load_conversation("off-1").await.unwrap().unwrap();
    let saved_results: Vec<(String, String)> = saved
        .messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|c| {
            (
                c.wire_id().to_owned(),
                c.result.as_ref().unwrap().content.clone(),
            )
        })
        .collect();
    let live_pairs: Vec<(String, String)> = live
        .iter()
        .map(|r| (r.tool_use_id.clone(), r.content.clone()))
        .collect();
    assert_eq!(saved_results, live_pairs);
    let history = serde_json::to_string(&saved).unwrap();
    assert!(
        !history.contains("TAIL-MARKER-ZZZ"),
        "the oversized tail is not in saved history"
    );
    assert_eq!(receipts(&dir), 2);

    // Restart: a fresh store reads the same history; the model pages the original back.
    let restarted = offload_store(&dir, LIMIT);
    let rebuilt = Arc::new(Mutex::new(String::new()));
    let reader = page_reader(big_ref.as_str().to_owned(), rebuilt.clone());
    let (exit, err) = ask(
        reader.clone(),
        &restarted,
        fixture_tools(&restarted),
        "off-1",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let seen = reader.seen.lock().unwrap().clone();
    let resumed = results(&seen[0]);
    let resumed_pairs: Vec<(String, String)> = resumed
        .iter()
        .map(|r| (r.tool_use_id.clone(), r.content.clone()))
        .collect();
    assert_eq!(
        resumed_pairs, live_pairs,
        "the first resumed request pairs the same results"
    );
    assert_eq!(*rebuilt.lock().unwrap(), big(), "byte-exact reconstruction");
    assert_eq!(seen.len(), 5, "four bounded pages, not one expansion");
    let last_page = results(seen.last().unwrap()).remove(0).content;
    assert!(last_page.contains(&format!("sha256 {:x}", Sha256::digest(big().as_bytes()))));
    assert!(last_page.contains(&format!("of {}", big().len())));
    assert_eq!(
        receipts(&dir),
        2,
        "no producer rerun and no new reference on resume"
    );
}

#[tokio::test]
async fn a_changed_limit_moves_the_same_body_across_the_boundary() {
    for (limit, offloaded) in [(LIMIT, true), (LIMIT + 1, false)] {
        let dir = TempDir::new().unwrap();
        let store = offload_store(&dir, limit);
        seeded(&store, "off-2").await;
        let provider = producer(&["plus1"]);
        let (exit, err) = ask(
            provider.clone(),
            &store,
            fixture_tools(&store),
            "off-2",
            dir.path(),
        )
        .await;
        assert_eq!(exit, ExitCode::SUCCESS, "{err}");
        let content = results(&provider.seen.lock().unwrap()[1]).remove(0).content;
        assert_eq!(content != plus_one(), offloaded, "limit {limit}");
        assert_eq!(receipts(&dir), usize::from(offloaded));
    }
}

// ── AC3: error and status preserved on every page ───────────────────────────

#[tokio::test]
async fn both_error_shapes_keep_their_status_on_the_excerpt_and_on_every_read() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-3").await;
    let provider = producer(&["errflag", "fails"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-3",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let live = results(&provider.seen.lock().unwrap()[1]);
    assert!(
        live.iter().all(|r| r.is_error),
        "an oversized error still reports error"
    );
    assert!(
        live.iter()
            .all(|r| r.content.starts_with("[output truncated"))
    );
    let refs: Vec<String> = live
        .iter()
        .map(|r| handles_in(&r.content).remove(0).as_str().to_owned())
        .collect();

    let restarted = offload_store(&dir, LIMIT);
    let reads = script(move |n, _| {
        if n == 0 {
            tool_uses(&[
                (
                    "r0",
                    READ_TOOL_NAME,
                    serde_json::json!({"reference": refs[0]}),
                ),
                (
                    "r1",
                    READ_TOOL_NAME,
                    serde_json::json!({"reference": refs[1]}),
                ),
            ])
        } else {
            done()
        }
    });
    let (exit, err) = ask(
        reads.clone(),
        &restarted,
        fixture_tools(&restarted),
        "off-3",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let pages = results(&reads.seen.lock().unwrap()[1]);
    assert_eq!(pages.len(), 2);
    for page in &pages {
        assert!(
            page.is_error,
            "the page keeps the failed producer's classification"
        );
        let header = page.content.split_once('\n').unwrap().0;
        assert!(header.contains("original result: error"), "{header}");
    }
    assert!(pages[1].content.contains("Tool execution failed: aé€😀"));
}

// ── AC3: authority; AC5: rewind ─────────────────────────────────────────────

#[tokio::test]
async fn copied_forged_and_rewound_references_read_nothing_but_the_producing_view_reads() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-5a").await;
    seeded(&store, "off-5b").await;
    let provider = producer(&["big"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-5a",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let reference = handles_in(&results(&provider.seen.lock().unwrap()[1])[0].content)
        .remove(0)
        .as_str()
        .to_owned();

    // One batch of reads, each of which must be refused with no content.
    let attempts = |references: Vec<String>| {
        script(move |n, _| {
            if n == 0 {
                let ids: Vec<String> = (0..references.len()).map(|i| format!("a{i}")).collect();
                let calls: Vec<_> = ids
                    .iter()
                    .zip(&references)
                    .map(|(id, r)| {
                        (
                            id.as_str(),
                            READ_TOOL_NAME,
                            serde_json::json!({"reference": r}),
                        )
                    })
                    .collect();
                tool_uses(&calls)
            } else {
                done()
            }
        })
    };
    let refused = format!("tout1-{}", "0".repeat(32));
    let forged = vec![
        reference.clone(),
        refused,
        sessions(&dir)
            .join("off-5a/tool-output")
            .display()
            .to_string(),
        format!("{reference}/../{reference}"),
    ];
    let copied = attempts(forged);
    let (exit, err) = ask(
        copied.clone(),
        &store,
        fixture_tools(&store),
        "off-5b",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    for denied in results(&copied.seen.lock().unwrap()[1]) {
        assert!(denied.is_error);
        assert_eq!(denied.content, OffloadReadError::Denied.to_string());
    }

    // Rewinding the producing session past the call revokes it, reference in hand.
    store.truncate_conversation("off-5a", 0).await.unwrap();
    let rewound = attempts(vec![reference.clone()]);
    let (exit, err) = ask(
        rewound.clone(),
        &store,
        fixture_tools(&store),
        "off-5a",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let outcome = results(&rewound.seen.lock().unwrap()[1]).remove(0);
    assert!(outcome.is_error);
    assert_eq!(outcome.content, OffloadReadError::Denied.to_string());
    assert_eq!(receipts(&dir), 0, "the discarded body was reclaimed");
}

// ── AC4: failed publication ─────────────────────────────────────────────────

#[tokio::test]
async fn a_failed_store_publishes_no_reference_and_no_body_anywhere() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-4").await;
    // The object directory cannot be created: a file is in its place.
    std::fs::create_dir_all(sessions(&dir).join("off-4")).unwrap();
    std::fs::write(sessions(&dir).join("off-4/tool-output"), b"in the way").unwrap();

    let provider = producer(&["big"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-4",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let result = results(&provider.seen.lock().unwrap()[1]).remove(0);
    assert!(result.is_error, "the operator-visible outcome is a failure");
    assert!(result.content.contains("withheld"), "{}", result.content);
    assert!(!result.content.contains("tout1-"));
    assert!(!result.content.contains("aé€😀"));

    let saved = store.load_conversation("off-4").await.unwrap().unwrap();
    let history = serde_json::to_string(&saved).unwrap();
    assert!(!history.contains("tout1-") && !history.contains("aé€😀"));
    for (path, bytes) in tree(&sessions(&dir)) {
        assert!(
            !String::from_utf8_lossy(&bytes).contains("aé€😀"),
            "{path} holds the withheld body"
        );
        assert!(!path.ends_with(".receipt"));
    }
}

// ── The real tools adapter: wiring, advertisement and Read ──────────────────

fn real_adapter(dir: &TempDir, storage: Arc<dyn StoragePort>) -> Arc<ToolSetAdapter> {
    Arc::new(ToolSetAdapter::new(
        dir.path().to_path_buf(),
        storage,
        Arc::new(ArcSwap::from_pointee(
            Arc::new(rustain::adapters::sandbox::NoOpSandbox)
                as Arc<dyn rustain::domain::ports::SandboxManager>,
        )),
        Arc::new(tokio::sync::RwLock::new(
            rustain::domain::models::SandboxPolicy::Permissive,
        )),
    ))
}

#[tokio::test]
async fn the_builtin_adapter_offloads_a_real_read_and_serves_it_back() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("notes.txt");
    let text: String = (0..400)
        .map(|n| format!("note {n:04} {}\n", "·".repeat(40)))
        .collect();
    std::fs::write(&file, &text).unwrap();
    let input = serde_json::json!({ "file_path": file });

    let plain = Arc::new(FileSystemStorage::with_workspace_root(
        sessions(&dir),
        dir.path().to_path_buf(),
    ));
    let direct = real_adapter(&dir, plain.clone())
        .execute("Read", input.clone(), CancellationToken::new())
        .await
        .unwrap()
        .content;
    assert!(
        !real_adapter(&dir, plain)
            .available_tools()
            .iter()
            .any(|t| t.name == READ_TOOL_NAME),
        "a store that does not offload advertises no reader"
    );

    let store = offload_store(&dir, direct.len() / 4);
    seeded(&store, "off-6").await;
    let adapter = real_adapter(&dir, store.clone());
    assert!(
        adapter
            .available_tools()
            .iter()
            .any(|t| t.name == READ_TOOL_NAME)
    );

    let rebuilt = Arc::new(Mutex::new(String::new()));
    let sink = rebuilt.clone();
    let provider = script(move |n, request| {
        if n == 0 {
            return tool_uses(&[("t-read", "Read", input.clone())]);
        }
        let offset = if n == 1 {
            Some(0)
        } else {
            let last = results(request).remove(0).content;
            let (header, text) = last.split_once('\n').unwrap();
            sink.lock().unwrap().push_str(text);
            next_offset(header)
        };
        match offset {
            Some(offset) => tool_uses(&[(
                &format!("read-{n}"),
                READ_TOOL_NAME,
                serde_json::json!({"reference": reference_of(request), "offset": offset}),
            )]),
            None => done(),
        }
    });
    let (exit, err) = ask(provider.clone(), &store, adapter, "off-6", dir.path()).await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    assert_eq!(*rebuilt.lock().unwrap(), direct);
    let first = results(&provider.seen.lock().unwrap()[1]).remove(0).content;
    assert!(first.starts_with("[output truncated"), "{first}");
    assert_eq!(receipts(&dir), 1);
}

/// The reference the model was issued, found in any earlier tool result of the request.
fn reference_of(request: &[Message]) -> String {
    request
        .iter()
        .flat_map(|m| &m.tool_results)
        .find_map(|r| handles_in(&r.content).into_iter().next())
        .expect("an issued reference earlier in the request")
        .as_str()
        .to_owned()
}

// ── Disclosure: a credential on either side of the excerpt boundary ─────────

#[tokio::test]
async fn a_result_carrying_a_credential_is_withheld_whole_wherever_it_sits() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-7").await;
    let provider = producer(&["secret_head", "secret_tail"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-7",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    for result in results(&provider.seen.lock().unwrap()[1]) {
        assert!(result.is_error);
        assert!(result.content.contains("withheld"), "{}", result.content);
        assert!(!result.content.contains("AKIA") && !result.content.contains("tout1-"));
    }
    assert_eq!(receipts(&dir), 0, "nothing readable was created");
    for (path, bytes) in tree(&sessions(&dir)) {
        assert!(!String::from_utf8_lossy(&bytes).contains("AKIA"), "{path}");
    }
}

// ── Mixed results: the text honors the limit, the image stays attached ──────

#[tokio::test]
async fn a_mixed_result_over_the_limit_is_withheld_not_inlined_and_not_text_offloaded() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-8").await;
    let provider = producer(&["image"]);
    let (exit, err) = ask(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-8",
        dir.path(),
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS, "{err}");
    let result = results(&provider.seen.lock().unwrap()[1]).remove(0);
    assert!(result.is_error, "{}", result.content);
    assert!(
        result.content.contains("images cannot be offloaded"),
        "{}",
        result.content
    );
    assert!(result.images.is_empty(), "no image reached the provider");
    assert!(!result.content.contains("tout1-"));
    assert_eq!(receipts(&dir), 0);
}

// ── A dry run writes nothing, even when the session already exists ──────────

#[tokio::test]
async fn a_resumed_dry_run_writes_nothing_to_the_store() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-9").await;
    let before = tree(&sessions(&dir));
    let provider = producer(&["big"]);
    let (_, err) = ask_with(
        provider.clone(),
        &store,
        fixture_tools(&store),
        "off-9",
        dir.path(),
        true,
    )
    .await;
    assert_eq!(tree(&sessions(&dir)), before, "{err}");
    assert_eq!(receipts(&dir), 0);
}

// ── Taint follows the reference into rows given to the provider ─────────────

#[tokio::test]
async fn rows_that_carry_a_tainted_or_unknown_reference_taint_the_turn() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-10").await;
    let issue = |tool: &'static str| {
        let store = store.clone();
        async move {
            store
                .offload_tool_output(
                    "off-10",
                    OffloadRequest {
                        tool_use_id: "t",
                        tool_name: tool,
                        is_error: false,
                        origin_tainted: false,
                        body: &plus_one(),
                    },
                )
                .await
                .unwrap()
                .unwrap()
        }
    };
    let tainted = issue("a2a__peer__skill").await;
    let ordinary = issue("Read").await;
    let row = |reference: &str| Message {
        role: rustain::domain::models::MessageRole::User,
        content: String::new(),
        images: vec![],
        tool_results: vec![ToolResultMessage {
            tool_use_id: "t".into(),
            content: format!("{EXCERPT_MARK}stored under reference {reference}; read it]"),
            is_error: false,
            images: vec![],
        }],
        tool_uses: vec![],
        context_prefix: None,
        reasoning_content: None,
        provider_replay: vec![],
    };
    let taints = |reference: &str| {
        let store = store.clone();
        let rows = [row(reference)];
        async move { tool_output_offload::history_taints_context(store.as_ref(), "off-10", &rows).await }
    };
    assert!(taints(tainted.as_str()).await);
    assert!(!taints(ordinary.as_str()).await);
    assert!(
        taints(&format!("tout1-{}", "0".repeat(32))).await,
        "unknown classification is not ordinary"
    );
    assert!(!tool_output_offload::history_taints_context(store.as_ref(), "off-10", &[]).await);
}

// ── Origin taint and cancellation at publication ────────────────────────────

#[tokio::test]
async fn a_remote_origin_result_is_tainted_whatever_the_tool_and_cancellation_publishes_nothing() {
    let dir = TempDir::new().unwrap();
    let store = offload_store(&dir, LIMIT);
    seeded(&store, "off-11").await;
    let request = ToolCallRequest {
        id: "t-origin".into(),
        tool_name: "Read".into(),
        input: serde_json::json!({}),
    };
    let ordinary = |text: String| {
        Ok(ToolResult {
            tool_use_id: "t-origin".into(),
            content: text,
            is_error: false,
            images: Vec::new(),
        })
    };
    let out = tool_output_offload::publish(
        store.as_ref(),
        "off-11",
        &request,
        ProvenanceTag::SelfOriginated,
        &CancellationToken::new(),
        ordinary(plus_one()),
    )
    .await
    .unwrap();
    let handle = handles_in(&out.content).remove(0);
    assert_eq!(
        store.tool_output_taint("off-11", handle.as_str()).await,
        Some(true),
        "the receipt restores the producer's taint on replay"
    );
    let local = tool_output_offload::publish(
        store.as_ref(),
        "off-11",
        &request,
        ProvenanceTag::UserOriginated,
        &CancellationToken::new(),
        ordinary(plus_one()),
    )
    .await
    .unwrap();
    let local = handles_in(&local.content).remove(0);
    assert_eq!(
        store.tool_output_taint("off-11", local.as_str()).await,
        Some(false)
    );

    let before = receipts(&dir);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let result = tool_output_offload::publish(
        store.as_ref(),
        "off-11",
        &request,
        ProvenanceTag::UserOriginated,
        &cancelled,
        ordinary(plus_one()),
    )
    .await;
    assert!(matches!(result, Err(ToolError::Cancelled)));
    assert_eq!(
        receipts(&dir),
        before,
        "the retired issuance left no reference"
    );
}
