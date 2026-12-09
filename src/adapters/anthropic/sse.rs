//! Lightweight SSE line buffer (~40 lines of core logic).
//! Buffers raw bytes from an HTTP response and emits complete SSE frames.

/// The largest single event (data plus one pending line) an honest Messages
/// stream sends; a stream that exceeds it is cut, not buffered.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// A complete SSE frame parsed from the byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

/// Buffers raw bytes and emits complete SSE frames.
///
/// Handles partial line buffering across chunk boundaries, multiple `data:` lines
/// per event (concatenated with `\n`), `event:` lines, comment lines (`:` prefix),
/// and `id:` lines (ignored).
pub struct SseLineBuffer {
    line_buf: Vec<u8>,
    current_event: String,
    current_data: Vec<String>,
    /// A CR ended the previous line; a following LF completes the same CRLF.
    after_cr: bool,
    /// Pending event bytes allowed before the buffer gives up.
    limit: usize,
    /// Bytes of `data:` lines held for the current event.
    data_bytes: usize,
    overflow: bool,
}

impl Default for SseLineBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl SseLineBuffer {
    pub fn new() -> Self {
        Self {
            line_buf: Vec::new(),
            current_event: String::new(),
            current_data: Vec::new(),
            after_cr: false,
            limit: usize::MAX,
            data_bytes: 0,
            overflow: false,
        }
    }

    /// A buffer that stops (and reports [`overflowed`](Self::overflowed)) once
    /// one pending event holds more than `limit` bytes.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::new()
        }
    }

    /// The event limit was exceeded; nothing further is buffered or emitted.
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// Feed raw bytes into the buffer. Returns any complete SSE frames.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if self.overflow {
            return frames;
        }

        for &byte in bytes {
            let crlf = self.after_cr && byte == b'\n';
            self.after_cr = byte == b'\r';
            if crlf {
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                // CR, LF and CRLF all end a line. Decode only a complete line:
                // HTTP chunks can split a UTF-8 codepoint anywhere. Invalid
                // sequences remain lossy as before.
                self.complete_line(&mut frames);
            } else {
                self.line_buf.push(byte);
                if self.line_buf.len() + self.data_bytes > self.limit {
                    self.overflow = true;
                    self.line_buf = Vec::new();
                    self.current_data = Vec::new();
                    return frames;
                }
            }
        }

        frames
    }

    /// End of stream: a trailing unterminated line and a pending event are
    /// complete, because services do not always close with a blank line.
    pub fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.line_buf.is_empty() {
            self.complete_line(&mut frames);
        }
        self.process_line("", &mut frames);
        frames
    }

    fn complete_line(&mut self, frames: &mut Vec<SseFrame>) {
        let mut line = std::mem::take(&mut self.line_buf);
        self.process_line(&String::from_utf8_lossy(&line), frames);
        line.clear();
        self.line_buf = line;
    }

    fn process_line(&mut self, line: &str, frames: &mut Vec<SseFrame>) {
        if line.is_empty() {
            // Blank line = end of event
            if !self.current_data.is_empty() {
                frames.push(SseFrame {
                    event: if self.current_event.is_empty() {
                        "message".to_string()
                    } else {
                        std::mem::take(&mut self.current_event)
                    },
                    data: self.current_data.join("\n"),
                });
                self.current_data.clear();
                self.data_bytes = 0;
            }
            // Always clear event name on blank line, even if no data was accumulated.
            // Prevents event name leaking into the next event.
            self.current_event.clear();
        } else if let Some(value) = line.strip_prefix("event:") {
            self.current_event = value.trim_start().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            self.data_bytes += value.len();
            self.current_data.push(value.trim_start().to_string());
        } else if line.starts_with("id:") || line.starts_with(':') {
            // id: lines and comments are ignored per SSE spec
        }
        // Unknown field names are also ignored per spec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story22_3_a_limited_buffer_stops_at_an_oversized_event() {
        let mut buf = SseLineBuffer::with_limit(64);
        assert_eq!(buf.feed(b"data: ok\n\n").len(), 1);
        // Many small data lines add up to one oversized event.
        let mut frames = 0;
        for _ in 0..40 {
            frames += buf.feed(b"data: 0123456789\n").len();
        }
        assert_eq!(frames, 0);
        assert!(buf.overflowed());
        assert!(buf.feed(b"\ndata: later\n\n").is_empty());
        // The default buffer is not limited.
        let mut open = SseLineBuffer::new();
        assert_eq!(
            open.feed(&[b"data: ".as_slice(), &[b'x'; 100_000], b"\n\n"].concat())
                .len(),
            1
        );
        assert!(!open.overflowed());
    }

    #[test]
    fn test_sse_buffer_complete_event() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "message_start");
        assert_eq!(frames[0].data, "{\"type\":\"message_start\"}");
    }

    #[test]
    fn test_sse_buffer_partial_lines() {
        let mut buf = SseLineBuffer::new();
        let f1 = buf.feed(b"event: content_block");
        assert!(f1.is_empty());
        let f2 = buf.feed(b"_delta\ndata: {\"ty");
        assert!(f2.is_empty());
        let f3 = buf.feed(b"pe\":\"text\"}\n\n");
        assert_eq!(f3.len(), 1);
        assert_eq!(f3[0].event, "content_block_delta");
        assert_eq!(f3[0].data, "{\"type\":\"text\"}");
    }

    #[test]
    fn test_sse_buffer_multi_data_lines() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: test\ndata: line1\ndata: line2\ndata: line3\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "line1\nline2\nline3");
    }

    #[test]
    fn test_sse_buffer_comment_lines_ignored() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b": this is a comment\nevent: ping\ndata: {}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "ping");
    }

    #[test]
    fn test_sse_buffer_id_lines_ignored() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"id: 123\nevent: test\ndata: hello\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "test");
        assert_eq!(frames[0].data, "hello");
    }

    #[test]
    fn test_sse_buffer_multiple_events() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(
            b"event: ping\ndata: {}\n\nevent: content_block_delta\ndata: {\"text\":\"hi\"}\n\n",
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event, "ping");
        assert_eq!(frames[1].event, "content_block_delta");
    }

    #[test]
    fn test_sse_buffer_crlf_handling() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: test\r\ndata: hello\r\n\r\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "hello");
    }

    #[test]
    fn test_sse_buffer_empty_data() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: test\ndata: \n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "");
    }

    #[test]
    fn test_sse_buffer_no_event_field_defaults_to_message() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"data: hello\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "message");
    }

    #[test]
    fn test_sse_buffer_blank_line_without_data_no_frame() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"\n\n\n");
        assert!(frames.is_empty());
    }

    #[test]
    fn test_sse_buffer_event_name_cleared_on_empty_data() {
        // Regression: event name from a data-less event must not leak into the next event.
        // Sequence: event:ping, blank line (no data), then data:hello, blank line.
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: ping\n\ndata: hello\n\n");
        // First blank line has no data -> no frame emitted, but event name must be cleared.
        // Second event has data but no event: line -> should default to "message", not "ping".
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "message");
        assert_eq!(frames[0].data, "hello");
    }

    #[test]
    fn split_utf8_codepoints_survive_every_byte_boundary() {
        let wire = "event: text\ndata: café 漢字 🦀\r\n\r\n".as_bytes();
        for split in 0..=wire.len() {
            let mut buffer = SseLineBuffer::new();
            let mut frames = buffer.feed(&wire[..split]);
            frames.extend(buffer.feed(&wire[split..]));
            assert_eq!(frames.len(), 1, "split={split}");
            assert_eq!(frames[0].data, "café 漢字 🦀", "split={split}");
        }
        let mut buffer = SseLineBuffer::new();
        let frames: Vec<_> = wire
            .iter()
            .flat_map(|byte| buffer.feed(std::slice::from_ref(byte)))
            .collect();
        assert_eq!(frames[0].data, "café 漢字 🦀");
    }

    #[test]
    fn malformed_utf8_is_lossy_after_complete_line() {
        let mut buffer = SseLineBuffer::new();
        assert!(buffer.feed(b"data: \xf0\x9f").is_empty());
        let frames = buffer.feed(b"\xff\n\n");
        assert_eq!(frames[0].data, "\u{fffd}\u{fffd}");
    }

    #[test]
    fn test_sse_buffer_malformed_utf8() {
        let mut buf = SseLineBuffer::new();
        // Invalid UTF-8 bytes get replaced with U+FFFD
        let frames = buf.feed(&[
            b'e', b'v', b'e', b'n', b't', b':', b' ', b't', b'e', b's', b't', b'\n', b'd', b'a',
            b't', b'a', b':', b' ', 0xFF, 0xFE, b'\n', b'\n',
        ]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "test");
        // Lossy conversion replaces invalid bytes
        assert!(frames[0].data.contains('\u{FFFD}'));
    }

    #[test]
    fn bare_cr_and_split_crlf_end_lines() {
        let mut buf = SseLineBuffer::new();
        let frames = buf.feed(b"event: a\rdata: one\r\rdata: two\r");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "a");
        assert_eq!(frames[0].data, "one");
        // The LF of a CRLF split across chunks is not a second (blank) line.
        assert!(buf.feed(b"\n").is_empty());
        let frames = buf.feed(b"\r\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "two");
    }

    #[test]
    fn finish_flushes_unterminated_final_event() {
        let mut buf = SseLineBuffer::new();
        assert!(buf.feed(b"data: {\"type\":\"done\"}\n").is_empty());
        let frames = buf.finish();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "{\"type\":\"done\"}");
        let mut buf = SseLineBuffer::new();
        assert!(buf.feed(b"data: tail").is_empty());
        assert_eq!(buf.finish()[0].data, "tail");
        assert!(SseLineBuffer::new().finish().is_empty());
    }
}
