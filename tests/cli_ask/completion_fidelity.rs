// Completion fidelity through the real `rustain ask` binary over an Ollama fixture: an
// incomplete provider stream is never a successful, stored reply. The decoder-level cases are
// unit tests beside each adapter; these witness the exit status and stderr of the front door.

const FIDELITY_PARTIAL: &str = "PARTIAL-REPLY-CANARY";

fn fidelity_line(done: Option<&str>, text: &str) -> String {
    let mut line = json!({
        "model": EVAL5_MODEL,
        "message": {"role": "assistant", "content": text},
        "done": done.is_some(),
    });
    if let Some(reason) = done {
        line["done_reason"] = json!(reason);
    }
    format!("{line}\n")
}

async fn fidelity_ask(body: String, format: &str) -> Output {
    let fixture = Eval5Ask::ollama(false, None).await;
    fixture.script("application/x-ndjson", [body]).await;
    fixture.run(format, &[]).await
}

fn fidelity_failed(output: &Output, stderr_needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains(stderr_needle), "stderr: {stderr}");
    assert!(
        !stdout.contains("\"stop_reason\": \"end_turn\"")
            && !stdout.contains("\"stop_reason\":\"end_turn\""),
        "no completed reply is reported: {stdout}"
    );
}

#[tokio::test]
async fn ask_json_succeeds_only_on_the_providers_own_done_record() {
    let output = fidelity_ask(
        format!(
            "{}{}",
            fidelity_line(None, "all of it"),
            fidelity_line(Some("stop"), "")
        ),
        "json",
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["stop_reason"], "end_turn", "{doc}");
    assert!(doc["response"].as_str().unwrap_or_default().contains("all of it"), "{doc}");
}

#[tokio::test]
async fn ask_json_fails_when_the_stream_is_truncated_before_done() {
    for format in ["json", "text"] {
        let output = fidelity_ask(fidelity_line(None, FIDELITY_PARTIAL), format).await;
        fidelity_failed(&output, "Error");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("before the model reported completion"), "{format}: {stderr}");
    }
}

#[tokio::test]
async fn ask_json_fails_on_an_unreadable_line_even_when_done_follows() {
    let body = format!(
        "{}{{\"model\":\"m\",\"mess\n{}",
        fidelity_line(None, FIDELITY_PARTIAL),
        fidelity_line(Some("stop"), "")
    );
    let output = fidelity_ask(body, "json").await;
    fidelity_failed(&output, "unreadable line");
}

#[tokio::test]
async fn ask_fails_when_the_provider_ended_the_reply_with_an_unknown_reason() {
    for reason in ["load", "unload", "novel_reason"] {
        let output = fidelity_ask(
            format!(
                "{}{}",
                fidelity_line(None, FIDELITY_PARTIAL),
                fidelity_line(Some(reason), "")
            ),
            "json",
        )
        .await;
        fidelity_failed(&output, "turn did not complete");
    }
}

#[tokio::test]
async fn ask_reports_an_output_limit_stop_as_max_tokens_not_as_end_turn() {
    let output = fidelity_ask(
        format!(
            "{}{}",
            fidelity_line(None, "cut off"),
            fidelity_line(Some("length"), "")
        ),
        "json",
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["stop_reason"], "max_tokens", "{doc}");
}
