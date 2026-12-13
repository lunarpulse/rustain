use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Output, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const EVAL5_MODEL: &str = "eval5-fixture-model";
const EVAL5_CANARY: &str = "local fixture write\n";
const EVAL5_PREFIX: &str = "before the boundary";
const EVAL5_FINAL: &str = "after the boundary";

struct Eval5Ask {
    root: tempfile::TempDir,
    data: tempfile::TempDir,
    server: MockServer,
    chat_path: &'static str,
}

impl Eval5Ask {
    async fn ollama(priced: bool, daily: Option<u32>) -> Self {
        Self::new("ollama", "/api/chat", "/api/tags", "", priced, daily).await
    }

    async fn new(
        kind: &str,
        chat_path: &'static str,
        readiness_path: &str,
        base_suffix: &str,
        priced: bool,
        daily: Option<u32>,
    ) -> Self {
        // Outside the system temp dir: the sandbox's /tmp writable root must
        // not contain HOME, or `--yolo` is refused as unbounded (Story 23.1).
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let data = tempfile::tempdir_in(env!("HOME")).unwrap();
        let server = MockServer::start().await;
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let workspace = fs::canonicalize(root.path().join("workspace")).unwrap();
        let data_path = fs::canonicalize(data.path()).unwrap();
        assert!(!data_path.starts_with(&workspace) && !workspace.starts_with(&data_path));
        // Both adapters are keyless; discovery is disabled and even a readiness
        // request is loopback and not a billable chat admission.
        let base_url = format!("{}{base_suffix}", server.uri());
        let mut config = format!(
            "model = {EVAL5_MODEL:?}\n[provider.{kind}]\nprovider_id = {kind:?}\n\
             model_id = {EVAL5_MODEL:?}\napi_key_env = \"\"\nsupports_tools = true\n\
             discover_models = false\nbase_url = {base_url:?}\n",
        );
        if priced {
            config.push_str(&format!(
                "[pricing.{EVAL5_MODEL}]\ninput_per_million = 1000000.0\n\
                 output_per_million = 2000000.0\ncache_read_per_million = 250000.0\n\
                 reasoning_per_million = 3000000.0\n"
            ));
        }
        if let Some(daily) = daily {
            config.push_str(&format!("[budget]\ndaily_limit_usd = {daily}.0\n"));
        }
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Mock::given(method("GET"))
            .and(path(readiness_path))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"models": [], "data": []})),
            )
            .mount(&server)
            .await;
        Self {
            root,
            data,
            server,
            chat_path,
        }
    }

    async fn script(&self, mime: &str, replies: impl IntoIterator<Item = String>) {
        for reply in replies {
            // Equal-priority mocks are tried in insertion order. Every POST,
            // even an unexpected one past the script, stays in the transcript.
            Mock::given(method("POST"))
                .and(path(self.chat_path))
                .respond_with(ResponseTemplate::new(200).set_body_raw(reply, mime))
                .up_to_n_times(1)
                .mount(&self.server)
                .await;
        }
    }

    async fn run(&self, format: &str, flags: &[&str]) -> Output {
        let root = self.root.path();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
        command
            .env_clear()
            .env("HOME", root.join("home"))
            .env(
            "RUSTAIN_CONFIG_DIR",
            {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                // An explicitly named config directory must already exist.
                let dir = root.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            },
        )
            .env("RUSTAIN_DATA_DIR", self.data.path())
            .env("TZ", "UTC")
            .current_dir(root.join("workspace"))
            .args([
                "ask",
                "Exercise the local fixture",
                "--yolo",
                "--output-format",
                format,
            ])
            .args(flags)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .expect("fixture CLI did not exit")
            .expect("launch fixture CLI")
    }

    async fn assert_calls(&self, count: usize) {
        let requests = self.server.received_requests().await.unwrap();
        let calls: Vec<_> = requests
            .iter()
            .filter(|request| {
                request.method.as_str() == "POST" && request.url.path() == self.chat_path
            })
            .collect();
        assert_eq!(calls.len(), count, "actual chat POSTs: {calls:?}");
        for (index, call) in calls.iter().enumerate() {
            let body: Value = serde_json::from_slice(&call.body).unwrap();
            assert_eq!(body["model"], EVAL5_MODEL, "{body}");
            assert_eq!(body["stream"], true, "{body}");
            if index > 0 {
                let tool_results = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|msg| {
                        msg["role"] == "tool"
                            && msg["content"]
                                .as_str()
                                .is_some_and(|content| content.starts_with("Successfully wrote "))
                    })
                    .count();
                assert_eq!(
                    tool_results, index,
                    "continuation must carry real tool results: {body}"
                );
            }
        }
    }

    fn assert_canary(&self, name: &str, written: bool) {
        let read = fs::read_to_string(self.root.path().join("workspace").join(name));
        if written {
            assert_eq!(read.unwrap(), EVAL5_CANARY);
        } else {
            assert_eq!(
                read.unwrap_err().kind(),
                std::io::ErrorKind::NotFound,
                "{name}"
            );
        }
    }

    fn ledger_dir(&self) -> PathBuf {
        self.data.path().join("usage")
    }

    fn seed(&self, rows: &str) -> PathBuf {
        let dir = self.ledger_dir();
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("prior.jsonl");
        fs::write(&file, rows).unwrap();
        file
    }

    fn new_receipts(&self, call_count: usize) -> Vec<Value> {
        let dir = self.ledger_dir();
        let mut rows = Vec::new();
        if dir.is_dir() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|ext| ext == "jsonl")
                    && path.file_name().unwrap() != "prior.jsonl"
                {
                    let contents = fs::read_to_string(path).unwrap();
                    rows.extend(parse_ndjson(&contents));
                }
            }
        }
        assert_eq!(
            rows.len(),
            call_count,
            "unexpected ledger receipts: {rows:?}"
        );
        rows
    }
}

fn eval5_write_args(canary: &str) -> String {
    json!({"file_path": canary, "content": EVAL5_CANARY}).to_string()
}

fn eval5_ollama_reply(
    text: &str,
    canary: Option<&str>,
    prompt: Option<u32>,
    output: u32,
) -> String {
    let mut response = json!({
        "model": EVAL5_MODEL, "done": true, "done_reason": "stop",
        "message": {"role": "assistant", "content": text}, "eval_count": output,
    });
    if let Some(prompt) = prompt {
        response["prompt_eval_count"] = json!(prompt);
    }
    if let Some(canary) = canary {
        response["done_reason"] = json!("tool_calls");
        response["message"]["tool_calls"] = json!([{
            "id": canary, "type": "function",
            "function": {"name": "Write", "arguments": eval5_write_args(canary)},
        }]);
    }
    format!("{response}\n")
}

fn eval5_assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn eval5_assert_json(output: &Output, version: &str, reason: Option<&str>, stop: &str) -> Value {
    eval5_assert_exit(output, i32::from(reason.is_some()));
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["schema_version"], version, "{doc}");
    assert_eq!(
        doc.get("limit_reason").and_then(Value::as_str),
        reason,
        "{doc}"
    );
    assert_eq!(doc["stop_reason"], stop, "{doc}");
    assert!(doc.get("error").is_none(), "{doc}");
    if reason.is_none() {
        assert!(doc.get("limit_reason").is_none(), "{doc}");
    }
    doc
}

fn eval5_assert_stream(
    output: &Output,
    version: &str,
    reason: Option<&str>,
    stop: &str,
    saw_text: bool,
) {
    eval5_assert_exit(output, i32::from(reason.is_some()));
    let events = parse_ndjson(std::str::from_utf8(&output.stdout).unwrap());
    let (terminal, earlier) = events.split_last().expect("structured terminal event");
    assert_eq!(terminal["type"], "turn_complete", "{events:?}");
    if let Some(reason) = reason {
        assert_eq!(terminal["limit_reason"], reason, "{events:?}");
    } else {
        assert!(terminal.get("limit_reason").is_none(), "{events:?}");
    }
    assert_eq!(terminal["stop_reason"], stop, "{events:?}");
    for event in &events {
        assert_eq!(event["schema_version"], version, "{event}");
    }
    assert!(
        earlier.iter().all(|event| {
            event["type"] != "turn_complete"
                && event["type"] != "error"
                && event.get("limit_reason").is_none()
        }),
        "contradictory terminal output: {events:?}"
    );
    assert_eq!(
        earlier.iter().any(|event| event["content"] == EVAL5_PREFIX),
        saw_text,
        "{events:?}"
    );
    assert_eq!(
        earlier.iter().any(|event| event["content"] == EVAL5_FINAL),
        reason.is_none(),
        "{events:?}"
    );
}

#[tokio::test]
async fn eval5_cli_limit_arguments_are_validated_before_ask_execution() {
    let fixture = Eval5Ask::ollama(true, None).await;
    fixture
        .script(
            "application/x-ndjson",
            [eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0)],
        )
        .await;
    for invalid in [
        "--max-turns=0",
        "--max-turns=-1",
        "--max-turns=1.5",
        "--max-turns=18446744073709551616",
        "--max-duration=0",
        "--max-duration=-1",
        "--max-duration=NaN",
        "--max-duration=inf",
        "--max-duration=seconds",
        "--max-duration=18446744073709551616",
        "--max-duration=1e9999",
        "--max-cost=0",
        "--max-cost=-1",
        "--max-cost=NaN",
        "--max-cost=inf",
        "--max-cost=USD",
        "--max-cost=1e9999",
    ] {
        let output = fixture.run("json", &[invalid]).await;
        eval5_assert_exit(&output, 2);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid value") && output.stdout.is_empty(),
            "{invalid}: {stderr}"
        );
    }
    fixture.assert_calls(0).await;
    fixture.new_receipts(0);
    let output = fixture
        .run(
            "json",
            &["--max-turns=1", "--max-duration=60", "--max-cost=0.01"],
        )
        .await;
    let json = eval5_assert_json(&output, "1.4", None, "end_turn");
    assert_eq!(json["response"], EVAL5_FINAL);
    fixture.assert_calls(1).await;
    fixture.new_receipts(1);
}

#[tokio::test]
async fn eval5_ask_setup_errors_preserve_structured_shape_across_versions() {
    let fixture = Eval5Ask::ollama(true, None).await;
    let missing = "eval5-missing-context.txt";
    for format in ["json", "stream-json"] {
        let mut inactive_fields = None;
        for (flags, version) in [
            (&["--file", missing][..], "1.3"),
            (&["--file", missing, "--max-turns=1"][..], "1.4"),
        ] {
            let output = fixture.run(format, flags).await;
            eval5_assert_exit(&output, 1);
            let doc: Value = if format == "json" {
                let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(doc.get("response").is_some_and(Value::is_null), "{doc}");
                doc
            } else {
                let events = parse_ndjson(std::str::from_utf8(&output.stdout).unwrap());
                let [event]: [Value; 1] = events.try_into().expect("one setup error event");
                assert_eq!(event["type"], "error", "{event}");
                assert!(event.get("stop_reason").is_none(), "{event}");
                event
            };
            assert_eq!(doc["schema_version"], version, "{doc}");
            assert!(doc.get("limit_reason").is_none(), "{doc}");
            let error = doc["error"].as_object().expect("structured setup error");
            assert_eq!(error.len(), 1, "{doc}");
            assert!(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| {
                        message.contains("cannot read file") && message.contains(missing)
                    }),
                "{doc}"
            );
            let mut fields = std::collections::BTreeSet::new();
            collect_field_paths(&doc, "", &mut fields);
            if let Some(inactive_fields) = &inactive_fields {
                assert_eq!(&fields, inactive_fields, "{format} setup error fields");
            } else {
                inactive_fields = Some(fields);
            }
        }
    }
    fixture.assert_calls(0).await;
    fixture.new_receipts(0);
}

#[tokio::test]
async fn eval5_ask_max_turns_stops_before_next_provider_call() {
    let mut active_fields = None;
    let mut inactive_fields = None;
    for (format, flags, request_second_tool, calls, reason) in [
        ("json", &["--max-turns=2"][..], false, 2, None),
        ("json", &["--max-turns=2"][..], true, 2, Some("max_turns")),
        ("json", &["--max-turns=3"][..], true, 3, None),
        ("json", &[][..], true, 3, None),
        ("stream-json", &["--max-turns=3"][..], true, 3, None),
        ("stream-json", &[][..], true, 3, None),
    ] {
        let fixture = Eval5Ask::ollama(true, None).await;
        let second = if request_second_tool {
            eval5_ollama_reply(EVAL5_PREFIX, Some("second.txt"), Some(0), 0)
        } else {
            eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0)
        };
        fixture
            .script(
                "application/x-ndjson",
                [
                    eval5_ollama_reply(EVAL5_PREFIX, Some("first.txt"), Some(1), 0),
                    second,
                    eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0),
                ],
            )
            .await;
        let output = fixture.run(format, flags).await;
        let stop = if reason.is_some() {
            "tool_use"
        } else {
            "end_turn"
        };
        let version = if flags.is_empty() { "1.3" } else { "1.4" };
        if format == "json" {
            let doc = eval5_assert_json(&output, version, reason, stop);
            let response = doc["response"].as_str().unwrap();
            assert!(response.contains(EVAL5_PREFIX), "{doc}");
            assert_eq!(response.contains(EVAL5_FINAL), reason.is_none(), "{doc}");
            if request_second_tool && reason.is_none() {
                let mut fields = std::collections::BTreeSet::new();
                collect_field_paths(&doc, "", &mut fields);
                if flags.is_empty() {
                    inactive_fields = Some(fields);
                } else {
                    active_fields = Some(fields);
                }
            }
        } else {
            eval5_assert_stream(&output, version, reason, stop, true);
        }
        fixture.assert_calls(calls).await;
        fixture.assert_canary("first.txt", true);
        fixture.assert_canary("second.txt", calls == 3);
        fixture.new_receipts(calls);
    }
    assert_eq!(
        inactive_fields.expect("v1.3 ordinary JSON fields"),
        active_fields.expect("v1.4 ordinary JSON fields"),
        "a nonfiring limit must not change the ordinary JSON field set"
    );
}

#[cfg(feature = "openai")]
#[tokio::test]
async fn eval5_ask_cost_limit_stops_after_mixed_cache_call() {
    // 4 uncached input × $1, 4 cached × $0.25, 2 ordinary output × $2,
    // 2 reasoning × $3 = $15 exactly. Ollama does not carry cache counters.
    let chunk = json!({"choices": [{"index": 0, "delta": {
        "content": EVAL5_PREFIX, "tool_calls": [{"index": 0, "id": "write-canary",
            "type": "function", "function": {"name": "Write", "arguments": eval5_write_args("cost.txt")}}],
    }, "finish_reason": "tool_calls"}]});
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 8, "completion_tokens": 4,
        "prompt_tokens_details": {"cached_tokens": 4}, "completion_tokens_details": {"reasoning_tokens": 2}}});
    let first = format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let chunk = json!({"choices": [{"index": 0, "delta": {"content": EVAL5_PREFIX}, "finish_reason": "stop"}]});
    let final_at_limit = format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let chunk = json!({"choices": [{"index": 0, "delta": {"content": EVAL5_FINAL}, "finish_reason": "stop"}]});
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 0, "completion_tokens": 0}});
    let last = format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n");

    for (format, flags, reply, blocked) in [
        ("json", &["--max-cost=16"][..], &first, false),
        (
            "stream-json",
            &["--max-cost=15", "--max-turns=1"][..],
            &first,
            true,
        ),
        ("text", &["--max-cost=14"][..], &first, true),
        ("json", &["--max-cost=15"][..], &final_at_limit, true),
    ] {
        let fixture = Eval5Ask::new(
            "openai-compatible",
            "/v1/chat/completions",
            "/v1/models",
            "/v1",
            true,
            None,
        )
        .await;
        fixture
            .script("text/event-stream", [reply.clone(), last.clone()])
            .await;
        let output = fixture.run(format, flags).await;
        match format {
            "stream-json" => {
                eval5_assert_stream(&output, "1.4", Some("max_cost"), "tool_use", true)
            }
            "text" => {
                eval5_assert_exit(&output, 1);
                let text = String::from_utf8(output.stdout).unwrap();
                let err = String::from_utf8(output.stderr).unwrap();
                assert!(
                    text.contains(EVAL5_PREFIX) && !text.contains(EVAL5_FINAL),
                    "{text}"
                );
                assert!(err.contains("Ask stopped: max_cost"), "{err}");
            }
            "json" if blocked => {
                let doc = eval5_assert_json(&output, "1.4", Some("max_cost"), "end_turn");
                assert_eq!(doc["response"], EVAL5_PREFIX, "{doc}");
            }
            _ => {
                let doc = eval5_assert_json(&output, "1.4", None, "end_turn");
                assert!(
                    doc["response"].as_str().unwrap().contains(EVAL5_FINAL),
                    "{doc}"
                );
            }
        }
        let calls = if blocked { 1 } else { 2 };
        fixture.assert_calls(calls).await;
        fixture.assert_canary("cost.txt", !blocked);
        let receipts = fixture.new_receipts(calls);
        assert!(
            receipts.iter().any(|row| row["provenance"] == "observed"
                && row["usage"]["tokensIn"] == 4
                && row["usage"]["cacheReadTokens"] == 4
                && row["usage"]["tokensOut"] == 4
                && row["usage"]["reasoningTokens"] == 2),
            "{receipts:?}"
        );
    }
}

#[tokio::test]
async fn eval5_ask_ollama_missing_counter_is_not_observed_zero() {
    let cost = &["--max-cost=2"][..];
    for (priced, prompt, flags, reason) in [
        (true, Some(0), cost, None),
        (true, None, cost, Some("accounting_error")),
        (false, Some(0), cost, Some("accounting_error")),
        (
            true,
            None,
            &["--max-cost=2", "--max-turns=1"][..],
            Some("accounting_error"),
        ),
    ] {
        let fixture = Eval5Ask::ollama(priced, None).await;
        fixture
            .script(
                "application/x-ndjson",
                [
                    eval5_ollama_reply(EVAL5_PREFIX, Some("zero.txt"), prompt, 0),
                    eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0),
                ],
            )
            .await;
        let output = fixture.run("json", flags).await;
        let allowed = reason.is_none();
        let doc = eval5_assert_json(
            &output,
            "1.4",
            reason,
            if allowed { "end_turn" } else { "tool_use" },
        );
        let response = doc["response"].as_str().unwrap();
        assert!(response.contains(EVAL5_PREFIX), "{doc}");
        assert_eq!(response.contains(EVAL5_FINAL), allowed, "{doc}");
        let calls = if allowed { 2 } else { 1 };
        fixture.assert_calls(calls).await;
        fixture.assert_canary("zero.txt", allowed);
        let receipts = fixture.new_receipts(calls);
        let provenance = if prompt.is_some() {
            "observed"
        } else {
            "unknown"
        };
        assert!(
            receipts.iter().all(|row| row["provenance"] == provenance
                && row["usage"]["tokensIn"] == 0
                && row["usage"]["tokensOut"] == 0),
            "{receipts:?}"
        );
    }
}

fn eval5_prior(model: &str, tokens: u32, provenance: Option<&str>, age_days: i64) -> String {
    let mut row = json!({
        "timestampMs": (chrono::Utc::now() - chrono::Duration::days(age_days)).timestamp_millis(),
        "sessionId": "prior", "conversationId": "prior", "providerId": "router", "model": model,
        "tier": "cheap_agentic", "stepKind": null, "escalationReason": "none",
        "usage": {"tokensIn": tokens, "tokensOut": 0, "parentCtx": 0}
    });
    if let Some(provenance) = provenance {
        row["provenance"] = json!(provenance);
    }
    format!("{row}\n")
}

#[tokio::test]
async fn eval5_ask_daily_budget_checks_prior_spend_and_the_settled_call() {
    for (daily, prior, tool, calls, reason, stop) in [
        (6, 4, true, 2, None, "end_turn"),
        (5, 5, true, 0, Some("daily_budget"), "cancelled"),
        (5, 4, true, 1, Some("daily_budget"), "tool_use"),
        (5, 4, false, 1, Some("daily_budget"), "end_turn"),
    ] {
        let fixture = Eval5Ask::ollama(true, Some(daily)).await;
        let seed = eval5_prior(EVAL5_MODEL, prior, Some("observed"), 0)
            + &eval5_prior(EVAL5_MODEL, 100, Some("observed"), 2);
        let prior_path = fixture.seed(&seed);
        fixture
            .script(
                "application/x-ndjson",
                [
                    eval5_ollama_reply(EVAL5_PREFIX, tool.then_some("daily.txt"), Some(1), 0),
                    eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0),
                ],
            )
            .await;
        let flags = match (calls, reason) {
            // Prior spend belongs only to the daily cap, not the invocation cap.
            (2, _) => &["--max-cost=2"][..],
            // Both paid limits hit exactly on the Nth call; daily must win.
            (1, Some(_)) => &["--max-cost=1", "--max-turns=1"][..],
            _ => &[][..],
        };
        let output = fixture.run("json", flags).await;
        let doc = eval5_assert_json(&output, "1.4", reason, stop);
        let response = doc["response"].as_str().unwrap();
        assert_eq!(response.contains(EVAL5_PREFIX), calls > 0, "{doc}");
        assert_eq!(response.contains(EVAL5_FINAL), calls == 2, "{doc}");
        fixture.assert_calls(calls).await;
        fixture.assert_canary("daily.txt", calls == 2);
        fixture.new_receipts(calls);
        assert_eq!(fs::read_to_string(prior_path).unwrap(), seed);
    }
}

#[tokio::test]
async fn eval5_ask_daily_budget_rejects_unpriced_unverified_or_malformed_rows() {
    let known_zero = eval5_prior(EVAL5_MODEL, 0, Some("observed"), 0);
    for (additional, allowed) in [
        (String::new(), true),
        (eval5_prior("eval5-unpriced", 0, Some("observed"), 0), false),
        (eval5_prior(EVAL5_MODEL, 0, None, 0), false),
        (eval5_prior(EVAL5_MODEL, 1, None, 0), false),
        (
            eval5_prior(EVAL5_MODEL, 5, Some("observed"), 0)
                + &eval5_prior(EVAL5_MODEL, 0, Some("unknown"), 0),
            false,
        ),
        ("{not valid JSONL}\n".into(), false),
    ] {
        let fixture = Eval5Ask::ollama(true, Some(5)).await;
        let seed = known_zero.clone() + &additional;
        let prior_path = fixture.seed(&seed);
        fixture
            .script(
                "application/x-ndjson",
                [
                    eval5_ollama_reply(EVAL5_PREFIX, Some("strict.txt"), Some(0), 0),
                    eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0),
                ],
            )
            .await;
        let calls = if allowed { 2 } else { 0 };
        if allowed {
            let output = fixture.run("json", &[]).await;
            let doc = eval5_assert_json(&output, "1.4", None, "end_turn");
            assert!(
                doc["response"].as_str().unwrap().contains(EVAL5_FINAL),
                "{doc}"
            );
        } else {
            let output = fixture.run("stream-json", &[]).await;
            eval5_assert_stream(&output, "1.4", Some("accounting_error"), "cancelled", false);
        }
        fixture.assert_calls(calls).await;
        fixture.assert_canary("strict.txt", allowed);
        fixture.new_receipts(calls);
        assert_eq!(fs::read_to_string(prior_path).unwrap(), seed);
    }
}

#[tokio::test]
async fn eval5_ask_daily_budget_fails_closed_on_ledger_path_error() {
    for broken in [false, true] {
        let fixture = Eval5Ask::ollama(true, Some(5)).await;
        let usage_dir = fixture.ledger_dir();
        if broken {
            // A file in place of the directory denies reads even when run as root.
            fs::write(&usage_dir, b"not a directory").unwrap();
        } else {
            fs::create_dir(&usage_dir).unwrap();
        }
        fixture
            .script(
                "application/x-ndjson",
                [
                    eval5_ollama_reply(EVAL5_PREFIX, Some("path.txt"), Some(0), 0),
                    eval5_ollama_reply(EVAL5_FINAL, None, Some(0), 0),
                ],
            )
            .await;
        let output = fixture.run("json", &[]).await;
        if broken {
            eval5_assert_json(&output, "1.4", Some("accounting_error"), "cancelled");
            assert_eq!(fs::read(&usage_dir).unwrap(), b"not a directory");
        } else {
            let doc = eval5_assert_json(&output, "1.4", None, "end_turn");
            assert!(
                doc["response"].as_str().unwrap().contains(EVAL5_FINAL),
                "{doc}"
            );
        }
        let calls = if broken { 0 } else { 2 };
        fixture.assert_calls(calls).await;
        fixture.assert_canary("path.txt", !broken);
        fixture.new_receipts(calls);
    }
}

/// Story 23.1 K8 (AC8): `rustain ask` prints the sandbox status as one stderr
/// line before the first provider request: when the provider fails the turn,
/// the "Sandbox off" line is the FIRST stderr line, ahead of the turn's own
/// failure text, and stdout keeps the selected format.
#[tokio::test]
async fn k8_ask_prints_the_sandbox_status_before_the_first_provider_request() {
    const NOTICE: &str =
        "Sandbox off ([sandbox].adapter = \"noop\"): tool commands run without OS confinement.";
    let fixture = Eval5Ask::ollama(false, None).await;
    Mock::given(method("POST"))
        .and(path(fixture.chat_path))
        .respond_with(ResponseTemplate::new(500).set_body_string("fixture failure"))
        .mount(&fixture.server)
        .await;

    let output = fixture.run("text", &["--sandbox-adapter", "noop"]).await;
    assert!(!output.status.success(), "a failed turn exits non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines = stderr.lines();
    // The session adds where the adapter came from after the status.
    assert!(
        lines.next().is_some_and(|l| l.starts_with(NOTICE)),
        "the sandbox notice must be the first stderr line: {stderr}"
    );
    assert!(
        lines.any(|line| !line.trim().is_empty()),
        "the turn's failure follows the notice: {stderr}"
    );

    let output = fixture
        .run("stream-json", &["--sandbox-adapter", "noop"])
        .await;
    assert!(!output.status.success(), "a failed turn exits non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().next().is_some_and(|l| l.starts_with(NOTICE)),
        "{stderr}"
    );
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        serde_json::from_str::<Value>(line)
            .unwrap_or_else(|e| panic!("stdout stays stream-json ({e}): {line}"));
    }
}

/// Story 23.1 review H1: a checkout's own `.rustain/config.toml` cannot switch
/// the sandbox off for `rustain ask --yolo`; the ignored key is named on the
/// status line.
#[tokio::test]
async fn h1_a_checkout_cannot_switch_the_sandbox_off() {
    let fixture = Eval5Ask::ollama(false, None).await;
    Mock::given(method("POST"))
        .and(path(fixture.chat_path))
        .respond_with(ResponseTemplate::new(500).set_body_string("fixture failure"))
        .mount(&fixture.server)
        .await;
    let dot = fixture.root.path().join("workspace/.rustain");
    fs::create_dir_all(&dot).unwrap();
    fs::write(dot.join("config.toml"), "[sandbox]\nadapter = \"noop\"\n").unwrap();
    let output = fixture.run("text", &[]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first = stderr.lines().next().unwrap_or_default();
    assert!(!first.starts_with("Sandbox off"), "{stderr}");
    assert!(
        stderr.contains("Ignored `[sandbox].adapter = \"noop\"`")
            && stderr.contains(".rustain/config.toml"),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
struct BackpressurePipe {
    reader: fs::File,
    writer: fs::File,
    capacity: i32,
}

#[cfg(target_os = "linux")]
impl BackpressurePipe {
    fn new() -> Self {
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut fds = [0; 2];
        // SAFETY: fds has space for two newly owned descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let reader = unsafe { fs::File::from_raw_fd(fds[0]) };
        let writer = unsafe { fs::File::from_raw_fd(fds[1]) };
        // SAFETY: writer is a pipe descriptor; Linux rounds to its minimum.
        assert!(unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) } > 0);
        let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
        assert!(capacity > 0);
        Self {
            reader,
            writer,
            capacity,
        }
    }

    fn state(&self) -> (i32, bool) {
        use std::os::fd::AsRawFd;
        let mut bytes: libc::c_int = 0;
        // SAFETY: bytes is valid writable storage, and both fds remain live.
        assert_eq!(
            unsafe { libc::ioctl(self.reader.as_raw_fd(), libc::FIONREAD, &mut bytes) },
            0
        );
        let mut pollfd = libc::pollfd {
            fd: self.writer.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut pollfd, 1, 0) } >= 0);
        (bytes, pollfd.revents & libc::POLLOUT == 0)
    }

    fn fill(&mut self) {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let fd = self.writer.as_raw_fd();
        // No CLI writes are in flight when this is called.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        loop {
            match self.writer.write(&[b'x'; 4096]) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("fill pipe: {e}"),
            }
        }
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        let (bytes, blocked) = self.state();
        assert!(
            bytes > 0 && blocked,
            "bytes={bytes}, capacity={}",
            self.capacity
        );
    }
}

/// A headless stop signal must cancel and reap the direct Bash command.
#[cfg(target_os = "linux")]
async fn assert_stop_reaps_bash(signal: Option<i32>, limited: bool, blocked_output: bool) {
    use std::os::unix::process::CommandExt as _;
    let fixture = Eval5Ask::ollama(false, None).await;
    let pid_file = fixture.root.path().join("workspace/bash.pid");
    let descendant_file = fixture.root.path().join("workspace/descendant.pid");
    let arguments = json!({
        "command": format!(
            "sleep 300 & echo $! > '{}'; echo $$ > '{}'; exec sleep 300",
            descendant_file.display(), pid_file.display()
        )
    })
    .to_string();
    let mut reply = json!({
        "model": EVAL5_MODEL, "done": true, "done_reason": "tool_calls",
        "message": {"role": "assistant", "content": "", "tool_calls": [{
            "id": "long", "type": "function",
            "function": {"name": "Bash", "arguments": arguments},
        }]},
        "eval_count": 1,
    });
    if signal.is_none() {
        reply["message"]["tool_calls"]
            .as_array_mut()
            .unwrap()
            .insert(
                0,
                json!({
                    "id": "write", "type": "function",
                    "function": {"name": "Write", "arguments": eval5_write_args("before-bash.txt")},
                }),
            );
    }
    fixture
        .script("application/x-ndjson", [format!("{reply}\n")])
        .await;
    let root = fixture.root.path();
    let stdout_path = root.join("ask.stdout");
    let stderr_path = root.join("ask.stderr");
    let mut output_pipe = blocked_output.then(BackpressurePipe::new);
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env(
            "RUSTAIN_CONFIG_DIR",
            {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                // An explicitly named config directory must already exist.
                let dir = root.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            },
        )
        .env("RUSTAIN_DATA_DIR", fixture.data.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(root.join("workspace"))
        .args(["ask", "Exercise the local fixture", "--yolo"])
        .stdin(std::process::Stdio::null())
        .stdout(fs::File::create(&stdout_path).unwrap())
        .stderr(fs::File::create(&stderr_path).unwrap())
        // The terminal's foreground group: rustain leads its own here.
        .process_group(0);
    if let Some(pipe) = &output_pipe {
        command.stdout(pipe.writer.try_clone().unwrap());
    }
    if signal.is_none() {
        command.args(["--max-duration=10", "--output-format=json"]);
    } else if limited {
        command.arg("--max-duration=120");
    }
    struct FixtureProcesses {
        child: std::process::Child,
        bash: Option<i32>,
        descendant_file: PathBuf,
    }
    impl Drop for FixtureProcesses {
        fn drop(&mut self) {
            let descendant = fs::read_to_string(&self.descendant_file)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok());
            for pid in [self.bash, descendant].into_iter().flatten() {
                // SAFETY: these are fixture-owned processes.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    let child = command.spawn().expect("launch fixture CLI");
    let group = child.id() as i32;
    let mut processes = FixtureProcesses {
        child,
        bash: None,
        descendant_file: descendant_file.clone(),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let bash_pid: i32 = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            && fs::read_link(format!("/proc/{pid}/exe"))
                .is_ok_and(|exe| exe.file_name().is_some_and(|name| name == "sleep"))
        {
            break pid;
        }
        let status = processes.child.try_wait().expect("check fixture CLI");
        if status.is_some() || std::time::Instant::now() >= deadline {
            let requests = fixture.server.received_requests().await;
            panic!(
                "the Bash command never started; status: {status:?}\nstdout: {}\nstderr: {}\nrequests: {requests:?}",
                fs::read_to_string(&stdout_path).unwrap_or_default(),
                fs::read_to_string(&stderr_path).unwrap_or_default(),
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    processes.bash = Some(bash_pid);
    let descendant: i32 = fs::read_to_string(&descendant_file)
        .expect("the pipe holder started")
        .trim()
        .parse()
        .expect("pipe holder PID");
    assert!(std::path::Path::new(&format!("/proc/{descendant}")).exists());
    let running = |pid: i32| {
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('Z'))
        })
    };
    assert!(running(bash_pid), "control: the command runs");
    if let Some(pipe) = &mut output_pipe {
        // Text mode emits no stdout until the turn finishes. Fill the pipe
        // only after the direct child is demonstrably running.
        pipe.fill();
        assert!(running(bash_pid));
    }
    if let Some(signal) = signal {
        // SAFETY: signalling the process group of our own child.
        assert_eq!(unsafe { libc::kill(-group, signal) }, 0);
    }
    // The security property first: the command stops.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while running(bash_pid) {
        if std::time::Instant::now() >= deadline {
            // SAFETY: cleaning up the leaked fixture processes.
            unsafe {
                libc::kill(bash_pid, libc::SIGKILL);
                libc::kill(-group, libc::SIGKILL);
            }
            panic!("the Bash command {bash_pid} kept running after ask was interrupted");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = processes.child.try_wait().unwrap() {
            break status;
        }
        assert!(std::time::Instant::now() < deadline, "ask did not exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        status.code(),
        Some(signal.map_or(1, |signal| 128 + signal)),
        "{status:?}"
    );
    if signal.is_none() {
        assert_eq!(
            fs::read_to_string(root.join("workspace/before-bash.txt")).unwrap(),
            EVAL5_CANARY
        );
        let output: Value = serde_json::from_slice(&fs::read(&stdout_path).unwrap()).unwrap();
        assert_eq!(output["limit_reason"], "max_duration", "{output}");
        fixture.assert_calls(1).await;
    }
    assert!(
        !std::path::Path::new(&format!("/proc/{bash_pid}")).exists(),
        "the direct Bash child was not reaped"
    );
    processes.bash = None;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r2_08_terminal_interrupt_stops_the_running_bash_command() {
    assert_stop_reaps_bash(Some(libc::SIGINT), false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r2_08_terminate_stops_the_running_bash_command() {
    assert_stop_reaps_bash(Some(libc::SIGTERM), false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r2_08_limited_terminal_interrupt_stops_the_running_bash_command() {
    assert_stop_reaps_bash(Some(libc::SIGINT), true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r2_08_limited_terminate_stops_the_running_bash_command() {
    assert_stop_reaps_bash(Some(libc::SIGTERM), true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r3_02_full_stdout_does_not_block_interrupt_cleanup() {
    assert_stop_reaps_bash(Some(libc::SIGINT), false, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r3_04_duration_deadline_reaps_bash_after_write() {
    assert_stop_reaps_bash(None, true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r3_03_interrupt_does_not_wait_for_stalled_provider() {
    use std::os::unix::process::CommandExt as _;

    let fixture = Eval5Ask::ollama(false, None).await;
    Mock::given(method("POST"))
        .and(path(fixture.chat_path))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
        .mount(&fixture.server)
        .await;
    let root = fixture.root.path();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env(
            "RUSTAIN_CONFIG_DIR",
            {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                // An explicitly named config directory must already exist.
                let dir = root.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            },
        )
        .env("RUSTAIN_DATA_DIR", fixture.data.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(root.join("workspace"))
        .args(["ask", "Exercise the local fixture", "--yolo"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    command.as_std_mut().process_group(0);
    let mut child = command.spawn().expect("launch fixture CLI");
    let group = child.id().unwrap() as i32;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if fixture
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| {
                request.method.as_str() == "POST" && request.url.path() == fixture.chat_path
            })
        {
            break;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "ask exited before provider admission"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "provider request never arrived"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // SAFETY: this group contains the fixture CLI.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("ask waited for the stalled provider")
        .unwrap();
    assert_eq!(status.code(), Some(128 + libc::SIGINT), "{status:?}");
}

#[cfg(target_os = "linux")]
async fn assert_blocked_render_stops() {
    use std::os::unix::process::CommandExt as _;

    let fixture = Eval5Ask::ollama(false, None).await;
    let reply = json!({
        "model": EVAL5_MODEL,
        "done": true,
        "done_reason": "stop",
        "message": {"role": "assistant", "content": "x".repeat(1024 * 1024)},
        "eval_count": 1,
    });
    let response =
        ResponseTemplate::new(200).set_body_raw(format!("{reply}\n"), "application/x-ndjson");
    Mock::given(method("POST"))
        .and(path(fixture.chat_path))
        .respond_with(response)
        .mount(&fixture.server)
        .await;
    let pipe = BackpressurePipe::new();
    let root = fixture.root.path();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env(
            "RUSTAIN_CONFIG_DIR",
            {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                // An explicitly named config directory must already exist.
                let dir = root.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            },
        )
        .env("RUSTAIN_DATA_DIR", fixture.data.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(root.join("workspace"))
        .args([
            "ask",
            "Exercise the local fixture",
            "--yolo",
            "--output-format=stream-json",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    command.stdout(pipe.writer.try_clone().unwrap());
    command.as_std_mut().process_group(0);
    let mut child = command.spawn().expect("launch fixture CLI");
    let group = child.id().unwrap() as i32;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (available, blocked) = pipe.state();
        let status = child.try_wait().expect("check fixture CLI");
        let requests = fixture.server.received_requests().await.unwrap();
        let admitted = requests.iter().any(|request| {
            request.method.as_str() == "POST" && request.url.path() == fixture.chat_path
        });
        assert!(
            status.is_none() && std::time::Instant::now() < deadline,
            "render did not block: status={status:?}, bytes={available}, capacity={}, writable={}, provider_admitted={admitted}",
            pipe.capacity,
            !blocked
        );
        // Linux checks free pipe slots for POLLOUT, not FIONREAD against the
        // nominal byte capacity. Small buffered diagnostics can occupy the
        // only slot while a large record cannot be written.
        if admitted && available != 0 && blocked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // SAFETY: this group contains the fixture CLI.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGTERM) }, 0);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("ask waited for blocked stderr")
        .unwrap();
    assert_eq!(status.code(), Some(128 + libc::SIGTERM), "{status:?}");
}

/// Story 22.4: a provider's own error text (here a 1 MiB body) never reaches
/// stderr: the Ollama error is a fixed summary, so there is no large diagnostic
/// for a stalled stderr to block on.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn r3_02_a_provider_error_body_never_reaches_stderr() {
    let fixture = Eval5Ask::ollama(false, None).await;
    Mock::given(method("POST"))
        .and(path(fixture.chat_path))
        .respond_with(ResponseTemplate::new(400).set_body_raw("x".repeat(1024 * 1024), "text/plain"))
        .mount(&fixture.server)
        .await;
    let root = fixture.root.path();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env(
            "RUSTAIN_CONFIG_DIR",
            {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                // An explicitly named config directory must already exist.
                let dir = root.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            },
        )
        .env("RUSTAIN_DATA_DIR", fixture.data.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(root.join("workspace"))
        .args([
            "ask",
            "Exercise the local fixture",
            "--yolo",
            "--output-format=stream-json",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .expect("run the fixture CLI");
    assert_eq!(output.status.code(), Some(1), "{:?}", output.status);
    assert!(
        output.stderr.len() < 16 * 1024 && !String::from_utf8_lossy(&output.stderr).contains("xxxx"),
        "stderr holds {} bytes",
        output.stderr.len()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn r3_02_full_stdout_writer_does_not_block_termination() {
    assert_blocked_render_stops().await;
}
