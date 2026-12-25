//! `session work-record` handler (Story 24.3): a read-only view of a session's durable per-task
//! work records. Nothing here writes, and nothing here calls a record authentic: the record is
//! unsigned and a process with the same user id can delete or cut it.

use std::io::Write;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::adapters::filesystem::FileSystemStorage;
use crate::domain::models::work_record as wr;

/// Output schema of the JSON forms.
const SCHEMA_VERSION: u32 = 1;
/// Tasks listed at most, and frames shown at most, in one run (the rest are counted).
const MAX_TASKS: usize = 500;
const MAX_FRAMES: usize = 1000;

fn status_word(record: &wr::Record) -> &'static str {
    match record.status {
        wr::Status::Open => "open",
        wr::Status::Ended(wr::EndOutcome::Completed) => "completed",
        wr::Status::Ended(wr::EndOutcome::Failed) => "failed",
        wr::Status::Ended(wr::EndOutcome::Cancelled) => "cancelled",
        wr::Status::Ended(wr::EndOutcome::Interrupted) => "interrupted",
        wr::Status::Ended(wr::EndOutcome::MaxTurns) => "max_turns",
        wr::Status::Ended(wr::EndOutcome::Limit) => "limit",
    }
}

/// Whether `c` is a format or bidirectional control that can reorder or hide text on a terminal.
pub(crate) fn is_display_control(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// Printable text only: control characters (C0, DEL, C1: ESC, newlines, U+009B) and
/// format/bidi controls in untrusted strings become `?`.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_display_control(c) {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// [`clean`] over every string of a JSON value, so even full-detail output carries none.
fn clean_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(clean(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(clean_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (clean(&key), clean_value(value)))
                .collect(),
        ),
        other => other,
    }
}

fn enum_text<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text,
        _ => String::new(),
    }
}

/// Decode `bytes` of `file`, naming the file when the record is corrupt or unsupported.
fn decode(file: &str, bytes: &[u8]) -> Result<wr::Record> {
    let record = wr::read(bytes)
        .map_err(|e| anyhow::anyhow!("{}: {}", clean(file), clean(&e.to_string())))?;
    let named = std::path::Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str());
    if record.task().map(|t| t.as_str()) != named && !record.frames.is_empty() {
        anyhow::bail!(
            "{}: the record names another task than its file",
            clean(file)
        );
    }
    Ok(record)
}

fn summary(task: &str, record: &wr::Record) -> Value {
    let begin = record.begin();
    let end = record.end();
    json!({
        "task": task,
        "status": status_word(record),
        "started_at_ms": record.frames.first().map(|f| f.at_ms),
        "surface": begin.map(|b| enum_text(&b.agent.surface)),
        "provider": begin.map(|b| clean(&b.model.provider)),
        "model": begin.map(|b| clean(&b.model.model)),
        "frames": record.frames.len(),
        "calls": end.map(|e| e.totals.calls),
        "cost_micros": end.map(|e| e.totals.cost_micros),
        "unpriced_calls": end.map(|e| e.totals.unpriced_calls),
        "complete": end.map(|e| e.complete),
        "gaps": end.map(|e| e.gaps.iter().map(enum_text).collect::<Vec<_>>()),
        "torn_tail": record.torn_tail,
        "signature": if record.signature_present { "signed by a later version, unverified" } else { "unsigned" },
    })
}

/// Run `rustain session work-record <session> [--task <id>] [--json]`.
///
/// # Errors
///
/// A corrupt or unsupported record is an error naming the file; nothing partial is printed
/// before the error.
pub async fn run_session_work_record(
    session: &str,
    task: Option<&str>,
    json_output: bool,
    storage: &FileSystemStorage,
    out: &mut dyn Write,
) -> Result<()> {
    let dir_of = |task: &str| {
        storage
            .sessions_dir()
            .join(session)
            .join("work-record")
            .join(format!("{task}.jsonl"))
            .display()
            .to_string()
    };
    if let Some(task) = task {
        let Some(bytes) = storage.read_work_record(session, task).await? else {
            bail!(
                "session {} has no work record for task {}",
                clean(session),
                clean(task)
            );
        };
        let record = decode(&dir_of(task), &bytes)?;
        let shown = record.frames.len().min(MAX_FRAMES);
        let frames: Vec<Value> = record.frames[..shown]
            .iter()
            .map(|f| clean_value(f.to_value()))
            .collect();
        if json_output {
            let doc = json!({
                "schema_version": SCHEMA_VERSION,
                "session": clean(session),
                "task": summary(&clean(task), &record),
                "frames": frames,
                "frames_not_shown": record.frames.len() - shown,
            });
            writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
        } else {
            writeln!(out, "Task {} ({})", clean(task), status_word(&record))?;
            for frame in &frames {
                writeln!(out, "{}", clean(&frame.to_string()))?;
            }
            if record.frames.len() > shown {
                writeln!(
                    out,
                    "... {} more frames not shown",
                    record.frames.len() - shown
                )?;
            }
            if record.torn_tail {
                writeln!(out, "The last line is cut off mid-write and was not read.")?;
            }
            if record.signature_present {
                writeln!(out, "Signed by a later version, unverified.")?;
            }
            writeln!(
                out,
                "This record is unsigned; it can be deleted or cut by a process with your user id."
            )?;
        }
        return Ok(());
    }

    let Some(tasks) = storage.list_work_records(session).await? else {
        if json_output {
            let doc = json!({
                "schema_version": SCHEMA_VERSION,
                "session": clean(session),
                "recorded": false,
                "tasks": [],
            });
            writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
        } else {
            writeln!(
                out,
                "No work record for session {}: none recorded.",
                clean(session)
            )?;
        }
        return Ok(());
    };
    let mut rows = Vec::new();
    for name in tasks.iter().take(MAX_TASKS) {
        let Some(bytes) = storage.read_work_record(session, name).await? else {
            continue;
        };
        let record = decode(&dir_of(name), &bytes)?;
        rows.push(summary(name, &record));
    }
    rows.sort_by_key(|row| row["started_at_ms"].as_i64().unwrap_or(0));
    let more = tasks.len().saturating_sub(MAX_TASKS);
    if json_output {
        let doc = json!({
            "schema_version": SCHEMA_VERSION,
            "session": clean(session),
            "recorded": true,
            "tasks": rows,
            "tasks_not_shown": more,
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
    } else {
        writeln!(
            out,
            "Work record of session {}: {} task(s)",
            clean(session),
            tasks.len()
        )?;
        for row in &rows {
            writeln!(
                out,
                "{}  {}  {}  {} call(s)  {} micro-USD{}",
                row["task"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                row["model"].as_str().unwrap_or("?"),
                row["calls"],
                row["cost_micros"],
                if row["complete"] == Value::Bool(false) {
                    "  incomplete"
                } else {
                    ""
                },
            )?;
        }
        if more > 0 {
            writeln!(out, "... {more} more task(s) not shown")?;
        }
        writeln!(
            out,
            "These records are unsigned; they can be deleted or cut by a process with your user id."
        )?;
    }
    Ok(())
}
