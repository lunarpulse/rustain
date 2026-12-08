//! Bounded `Content-Length` framing for the one-shot language-server exchange
//! (Story 23.12, AC5).
//!
//! Every limit is enforced before the bytes are buffered: a header line, the
//! header block, one frame, the whole exchange and the message count. A server
//! that exceeds any of them ends the check; nothing is collected unbounded and
//! truncated later.

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// One frame's body.
pub(super) const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Everything read from the server during one check, headers included.
pub(super) const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
/// Messages read from the server during one check.
pub(super) const MAX_MESSAGES: usize = 4096;
const MAX_HEADER_LINE: usize = 256;
const MAX_HEADER_LINES: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FrameError {
    /// The server closed its output before a complete message.
    Closed,
    /// The framing or the JSON is invalid.
    Malformed,
    /// A frame, the exchange or the message count is over its limit.
    TooLarge,
    /// The pipe failed.
    Io,
}

/// What one check may still read from the server.
#[derive(Debug, Default)]
pub(super) struct Budget {
    bytes: usize,
    messages: usize,
}

impl Budget {
    fn spend(&mut self, bytes: usize) -> Result<(), FrameError> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > MAX_TOTAL_BYTES {
            return Err(FrameError::TooLarge);
        }
        Ok(())
    }

    fn message(&mut self) -> Result<(), FrameError> {
        self.messages += 1;
        if self.messages > MAX_MESSAGES {
            return Err(FrameError::TooLarge);
        }
        Ok(())
    }
}

async fn header_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    budget: &mut Budget,
) -> Result<String, FrameError> {
    let mut line = Vec::new();
    let read = (&mut *reader)
        .take(MAX_HEADER_LINE as u64 + 1)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| FrameError::Io)?;
    if read == 0 {
        return Err(FrameError::Closed);
    }
    // A line without its terminator is over the cap or cut off by the end of the stream.
    if line.pop() != Some(b'\n') {
        return Err(FrameError::Malformed);
    }
    budget.spend(read)?;
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| FrameError::Malformed)
}

/// Read one message. The body is allocated only after its declared length passed
/// the frame and exchange limits.
pub(super) async fn read_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    budget: &mut Budget,
) -> Result<Value, FrameError> {
    budget.message()?;
    let mut length: Option<usize> = None;
    for _ in 0..MAX_HEADER_LINES {
        let line = header_line(reader, budget).await?;
        if line.is_empty() {
            let length = length.ok_or(FrameError::Malformed)?;
            if length > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge);
            }
            budget.spend(length)?;
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).await.map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    FrameError::Closed
                } else {
                    FrameError::Io
                }
            })?;
            return serde_json::from_slice(&body).map_err(|_| FrameError::Malformed);
        }
        let (name, value) = line.split_once(':').ok_or(FrameError::Malformed)?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(FrameError::Malformed);
            }
            length = Some(value.trim().parse().map_err(|_| FrameError::Malformed)?);
        }
    }
    Err(FrameError::Malformed)
}

/// Write one message to the server.
pub(super) async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(message)?;
    writer
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn read(bytes: &[u8]) -> Result<Value, FrameError> {
        read_message(
            &mut tokio::io::BufReader::new(bytes),
            &mut Budget::default(),
        )
        .await
    }

    fn framed(body: &str) -> Vec<u8> {
        format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[tokio::test]
    async fn a_well_formed_frame_round_trips_and_other_headers_are_ignored() {
        let mut bytes = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n".to_vec();
        bytes.extend(framed(r#"{"id":1}"#));
        assert_eq!(read(&bytes).await, Ok(json!({"id": 1})));
        let mut written = Vec::new();
        write_message(&mut written, &json!({"id": 2}))
            .await
            .unwrap();
        assert_eq!(read(&written).await, Ok(json!({"id": 2})));
    }

    #[tokio::test]
    async fn framing_violations_are_malformed_not_partial_reads() {
        assert_eq!(
            read(b"\r\n{}").await,
            Err(FrameError::Malformed),
            "no length"
        );
        assert_eq!(
            read(b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}").await,
            Err(FrameError::Malformed),
            "duplicate length"
        );
        assert_eq!(
            read(b"Content-Length: x\r\n\r\n{}").await,
            Err(FrameError::Malformed)
        );
        assert_eq!(read(&framed("not json")).await, Err(FrameError::Malformed));
        let long = format!("X-Pad: {}\r\n\r\n", "a".repeat(MAX_HEADER_LINE));
        assert_eq!(
            read(long.as_bytes()).await,
            Err(FrameError::Malformed),
            "long header"
        );
        assert_eq!(
            read(b"Content-Length: 5").await,
            Err(FrameError::Malformed),
            "no terminator"
        );
    }

    #[tokio::test]
    async fn a_closed_stream_is_closed_even_mid_frame() {
        assert_eq!(read(b"").await, Err(FrameError::Closed));
        assert_eq!(
            read(b"Content-Length: 9\r\n\r\n{}").await,
            Err(FrameError::Closed)
        );
    }

    #[tokio::test]
    async fn an_oversized_frame_is_refused_before_its_body_is_read() {
        let header = format!("Content-Length: {}\r\n\r\n", MAX_FRAME_BYTES + 1);
        // No body follows: a reader that tried to buffer it would report Closed instead.
        assert_eq!(read(header.as_bytes()).await, Err(FrameError::TooLarge));
    }

    #[tokio::test]
    async fn the_exchange_and_message_budgets_end_the_check() {
        let frame = framed(&format!(
            r#"{{"pad":"{}"}}"#,
            "a".repeat(MAX_FRAME_BYTES / 2)
        ));
        let mut stream = Vec::new();
        for _ in 0..16 {
            stream.extend(&frame);
        }
        let mut reader = tokio::io::BufReader::new(stream.as_slice());
        let mut budget = Budget::default();
        let mut outcome = Ok(Value::Null);
        for _ in 0..16 {
            outcome = read_message(&mut reader, &mut budget).await;
            if outcome.is_err() {
                break;
            }
        }
        assert_eq!(outcome, Err(FrameError::TooLarge), "total bytes");

        let small = framed("{}").repeat(MAX_MESSAGES + 1);
        let mut reader = tokio::io::BufReader::new(small.as_slice());
        let mut budget = Budget::default();
        for _ in 0..MAX_MESSAGES {
            read_message(&mut reader, &mut budget).await.unwrap();
        }
        assert_eq!(
            read_message(&mut reader, &mut budget).await,
            Err(FrameError::TooLarge),
            "message count"
        );
    }
}
