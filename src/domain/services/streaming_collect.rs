//! Streaming-text collection — shared helper for paths that buffer a
//! `Stream<Item = StreamChunk>` into a single `String`.
//!
//! Established Story 8.0a Phase 4 (Winston Decision Gate amendment) to
//! consolidate two pre-existing duplicates: `event_loop.rs::collect_completion_text`
//! (used by title generation) and `handlers/compaction.rs::collect_text_chunks`
//! (used by compaction summary). Both now route through this single domain helper.
//!
//! Returns `Err` on `StreamChunk::Error`; ignores non-Text chunks.

#![allow(dead_code)]

use crate::domain::models::StreamChunk;

/// Collect the text of a completed reply into a single `String`.
///
/// Returns `Err` on `StreamChunk::Error` and when the stream ends without the
/// provider's own `EndTurn` terminal: a reply cut off by the output limit
/// (`MaxTokens`), refused, or never terminated is incomplete, so a caller that
/// stores the text (a compaction summary, a memory consolidation) never keeps
/// a truncated one. Ignores non-Text chunks.
pub async fn collect_text(
    stream: impl futures::Stream<Item = StreamChunk>,
) -> anyhow::Result<String> {
    collect(stream, false).await
}

/// Like [`collect_text`], but a reply the output limit cut off (`MaxTokens`) is
/// accepted: for a caller that asked for a short text and trims it anyway (a
/// conversation title). Every other incomplete ending is still an error.
pub async fn collect_text_allowing_truncation(
    stream: impl futures::Stream<Item = StreamChunk>,
) -> anyhow::Result<String> {
    collect(stream, true).await
}

async fn collect(
    stream: impl futures::Stream<Item = StreamChunk>,
    allow_max_tokens: bool,
) -> anyhow::Result<String> {
    use crate::domain::models::StopReason;
    use futures::StreamExt;
    futures::pin_mut!(stream);

    let mut text = String::new();
    let mut completed = false;
    while let Some(chunk) = stream.next().await {
        match chunk {
            StreamChunk::Text { content, .. } => {
                text.push_str(&content);
            }
            StreamChunk::Error { content } => {
                anyhow::bail!("Stream error: {}", content);
            }
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal: true,
            } => {
                completed = stop_reason == StopReason::EndTurn
                    || (allow_max_tokens && stop_reason == StopReason::MaxTokens);
            }
            _ => {}
        }
    }
    if !completed {
        anyhow::bail!("Stream ended before the provider completed the reply");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::StopReason;
    use futures::stream;

    fn text(content: &str) -> StreamChunk {
        StreamChunk::Text {
            content: content.into(),
            parent_tool_use_id: None,
        }
    }

    #[tokio::test]
    async fn a_reply_ended_by_the_providers_own_end_turn_is_collected() {
        let chunks = vec![
            text("a"),
            text("b"),
            StreamChunk::provider_terminal(StopReason::EndTurn),
        ];
        assert_eq!(collect_text(stream::iter(chunks)).await.unwrap(), "ab");
    }

    /// A summary or memory proposal cut off, refused or never terminated is not stored.
    #[tokio::test]
    async fn an_incomplete_reply_is_never_collected_as_text() {
        let cases: Vec<(&str, Vec<StreamChunk>)> = vec![
            ("eof", vec![text("a")]),
            (
                "inferred",
                vec![
                    text("a"),
                    StreamChunk::inferred_terminal(StopReason::EndTurn),
                ],
            ),
            (
                "truncated",
                vec![
                    text("a"),
                    StreamChunk::provider_terminal(StopReason::MaxTokens),
                ],
            ),
            (
                "refused",
                vec![
                    text("a"),
                    StreamChunk::provider_terminal(StopReason::Cancelled),
                ],
            ),
            (
                "tool use",
                vec![
                    text("a"),
                    StreamChunk::provider_terminal(StopReason::ToolUse),
                ],
            ),
        ];
        for (label, chunks) in cases {
            assert!(collect_text(stream::iter(chunks)).await.is_err(), "{label}");
        }
    }

    /// A title is short by design: an output-limit stop is accepted, nothing else incomplete is.
    #[tokio::test]
    async fn a_title_may_be_cut_by_the_output_limit_but_not_otherwise_incomplete() {
        let cut = vec![
            text("A long ti"),
            StreamChunk::provider_terminal(StopReason::MaxTokens),
        ];
        assert_eq!(
            collect_text_allowing_truncation(stream::iter(cut))
                .await
                .unwrap(),
            "A long ti"
        );
        let eof = vec![text("A long ti")];
        assert!(
            collect_text_allowing_truncation(stream::iter(eof))
                .await
                .is_err()
        );
    }
}
