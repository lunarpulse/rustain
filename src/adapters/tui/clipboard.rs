//! Clipboard operations: OSC 52 protocol and file fallback.
//! Adapter layer — writes to /dev/tty or filesystem.
// Covers: FR116, UX-DR68

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

/// Result of a clipboard copy operation.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardResult {
    /// Successfully copied via OSC 52 escape sequence.
    Osc52Success,
    /// Fell back to writing to a file.
    FallbackSuccess(PathBuf),
    /// All methods failed.
    Failed(String),
}

/// Copy text content to the system clipboard.
/// Tries OSC 52 first, falls back to file write.
pub fn copy_to_clipboard(content: &str) -> ClipboardResult {
    let strategy = clipboard_strategy();

    match strategy {
        Strategy::Osc52 | Strategy::Auto => {
            if let Ok(()) = write_osc52(content) {
                return ClipboardResult::Osc52Success;
            }
            if matches!(strategy, Strategy::Osc52) {
                return ClipboardResult::Failed("OSC 52 write failed".to_string());
            }
            // Auto: fall through to file
            match write_fallback(content) {
                Ok(path) => ClipboardResult::FallbackSuccess(path),
                Err(e) => ClipboardResult::Failed(format!("All clipboard methods failed: {}", e)),
            }
        }
        Strategy::File => match write_fallback(content) {
            Ok(path) => ClipboardResult::FallbackSuccess(path),
            Err(e) => ClipboardResult::Failed(format!("File fallback failed: {}", e)),
        },
    }
}

/// Copy PRIVATE text (an operator instruction) with OSC 52 ONLY. It never falls back to the
/// clipboard file, whatever `RUSTAIN_CLIPBOARD` says: a failure writes nothing anywhere and the
/// result names no text.
pub fn copy_private(content: &str) -> ClipboardResult {
    copy_private_with(content, write_osc52)
}

fn copy_private_with(content: &str, write: impl FnOnce(&str) -> io::Result<()>) -> ClipboardResult {
    match write(content) {
        Ok(()) => ClipboardResult::Osc52Success,
        Err(_) => ClipboardResult::Failed(PRIVATE_COPY_UNAVAILABLE.to_string()),
    }
}

/// Shown when a private copy cannot be made: no file was written and the text is not repeated.
pub const PRIVATE_COPY_UNAVAILABLE: &str = "copy unavailable: this terminal did not take an OSC 52 clipboard write (nothing was saved to a file)";

/// Write content to the system clipboard via OSC 52 escape sequence.
/// Writes to /dev/tty to avoid contention with ratatui's stdout buffer.
pub fn write_osc52(content: &str) -> io::Result<()> {
    // Write to /dev/tty directly to bypass ratatui's stdout buffer
    let tty_path = std::path::Path::new("/dev/tty");
    if !tty_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "TTY not available. Set RUSTAIN_CLIPBOARD=file to use file fallback",
        ));
    }
    let mut tty = fs::OpenOptions::new().write(true).open(tty_path)?;
    write_osc52_to(&mut tty, content)
}

fn write_osc52_to(writer: &mut impl Write, content: &str) -> io::Result<()> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
    writer.write_all(b"\x1b]52;c;")?;
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\x07")?;
    writer.flush()
}

/// Write content to the fallback clipboard file.
/// Creates ~/.rustain/clipboard.txt with 0o600 permissions.
pub fn write_fallback(content: &str) -> io::Result<PathBuf> {
    let data_dir = crate::infrastructure::paths::data_dir().map_err(io::Error::other)?;
    fs::create_dir_all(&data_dir)?;
    let path = data_dir.join("clipboard.txt");
    fs::write(&path, content)?;

    // Set file permissions to 0o600 (owner read/write only)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(path)
}

#[derive(Debug, Clone, Copy)]
enum Strategy {
    Osc52,
    File,
    Auto,
}

fn clipboard_strategy() -> Strategy {
    match crate::infrastructure::utils::env_var_trimmed("RUSTAIN_CLIPBOARD").as_deref() {
        Some("osc52") => Strategy::Osc52,
        Some("file") => Strategy::File,
        _ => Strategy::Auto,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The private copy never touches the clipboard file, even when the operator forces the
    /// file strategy, and a failed terminal write is an honest notice that repeats no text.
    #[test]
    #[serial_test::serial(rustain_data_dir)]
    fn a_private_copy_never_writes_the_clipboard_file() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("clipboard.txt");
        std::fs::write(&existing, b"earlier clipboard").unwrap();
        let _env = EnvRestore::set(tmp.path());
        let failed = copy_private_with("SECRET-INSTRUCTION", |_| {
            Err(io::Error::other("tty write failed: SECRET-INSTRUCTION"))
        });
        let ClipboardResult::Failed(reason) = failed else {
            panic!("a failed terminal write is a failure");
        };
        assert!(!reason.contains("SECRET-INSTRUCTION"), "{reason}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"earlier clipboard");
        let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "no new file anywhere under the data dir");
        // The general helper under the same env DOES use the file (positive control).
        assert!(matches!(
            copy_to_clipboard("general text"),
            ClipboardResult::FallbackSuccess(_)
        ));
        assert_eq!(std::fs::read(&existing).unwrap(), b"general text");
    }

    /// A normal private copy emits exactly one OSC 52 sequence carrying the text.
    #[test]
    fn a_private_copy_emits_exactly_one_osc52_with_the_text() {
        use base64::Engine;
        let mut bytes = Vec::new();
        let result = copy_private_with("line one\nline two", |text| {
            write_osc52_to(&mut bytes, text)
        });
        assert_eq!(result, ClipboardResult::Osc52Success);
        let wire = String::from_utf8(bytes).unwrap();
        assert_eq!(wire.matches("\x1b]52;c;").count(), 1);
        let payload = wire
            .trim_start_matches("\x1b]52;c;")
            .trim_end_matches('\x07');
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap();
        assert_eq!(decoded, b"line one\nline two");
    }

    #[test]
    fn story21_5_review_osc52_writes_framing_without_a_second_payload_copy() {
        #[derive(Default)]
        struct Writes(Vec<Vec<u8>>);
        impl Write for Writes {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.push(bytes.to_vec());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        use base64::Engine;
        let content = format!("界\x1b{}", "x".repeat(1_000_000));
        let mut writes = Writes::default();
        write_osc52_to(&mut writes, &content).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
        assert_eq!(
            writes.0.concat(),
            [b"\x1b]52;c;".as_slice(), encoded.as_bytes(), b"\x07"].concat()
        );
        assert_eq!(
            writes.0.len(),
            3,
            "framing must not duplicate the full base64 payload"
        );
        assert_eq!(writes.0[0], b"\x1b]52;c;");
        assert_eq!(writes.0[1], encoded.as_bytes());
        assert_eq!(writes.0[2], b"\x07");
    }

    #[test]
    fn osc52_sequence_format() {
        // We can't easily test /dev/tty writes, but we can verify the format logic
        use base64::Engine;
        let content = "hello world";
        let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
        let sequence = format!("\x1b]52;c;{}\x07", encoded);
        assert!(sequence.starts_with("\x1b]52;c;"));
        assert!(sequence.ends_with('\x07'));
        // Verify base64 decodes back
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .unwrap();
        assert_eq!(std::str::from_utf8(&decoded).unwrap(), content);
    }

    /// Restores `RUSTAIN_DATA_DIR` and `RUSTAIN_CLIPBOARD` on every path, panics included.
    pub(crate) struct EnvRestore {
        data_dir: Option<String>,
        clipboard: Option<String>,
    }

    impl EnvRestore {
        pub(crate) fn set(data_dir: &std::path::Path) -> Self {
            let saved = Self {
                data_dir: std::env::var("RUSTAIN_DATA_DIR").ok(), // CONFORMANCE_EXCEPTION: test-only env var save/restore for tempdir isolation
                clipboard: std::env::var("RUSTAIN_CLIPBOARD").ok(), // CONFORMANCE_EXCEPTION: test-only env var save/restore for the file clipboard strategy
            };
            unsafe {
                std::env::set_var("RUSTAIN_DATA_DIR", data_dir.as_os_str()); // CONFORMANCE_EXCEPTION: test-only env var save/restore for tempdir isolation
                std::env::set_var("RUSTAIN_CLIPBOARD", "file"); // CONFORMANCE_EXCEPTION: test-only env var save/restore for the file clipboard strategy
            }
            saved
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.data_dir.take() {
                Some(v) => unsafe { std::env::set_var("RUSTAIN_DATA_DIR", v) }, // CONFORMANCE_EXCEPTION: test-only env var save/restore for tempdir isolation
                None => unsafe { std::env::remove_var("RUSTAIN_DATA_DIR") }, // CONFORMANCE_EXCEPTION: test-only env var save/restore for tempdir isolation
            }
            match self.clipboard.take() {
                Some(v) => unsafe { std::env::set_var("RUSTAIN_CLIPBOARD", v) }, // CONFORMANCE_EXCEPTION: test-only env var save/restore for the file clipboard strategy
                None => unsafe { std::env::remove_var("RUSTAIN_CLIPBOARD") }, // CONFORMANCE_EXCEPTION: test-only env var save/restore for the file clipboard strategy
            }
        }
    }

    /// Front door: the production `copy_to_clipboard` every copy site injects, under
    /// `RUSTAIN_CLIPBOARD=file` (the sink the native copy legs read back).
    #[test]
    #[serial_test::serial(rustain_data_dir)]
    fn file_strategy_copy_writes_the_exact_bytes_under_the_data_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("clipboard.txt");
        // Seed a wider-mode file so a dropped `set_permissions` stays visible under any umask.
        std::fs::write(&target, "stale").expect("seed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
                .expect("seed mode");
            let seeded = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                seeded, 0o644,
                "control: the seeded file is wider than 0o600"
            );
        }

        let text = "  Compare\n\x1b[0m end  ";
        let result = {
            let _env = EnvRestore::set(tmp.path());
            copy_to_clipboard(text)
        };

        assert_eq!(result, ClipboardResult::FallbackSuccess(target.clone()));
        assert_eq!(
            std::fs::read(&target).expect("read"),
            text.as_bytes(),
            "the file holds the input byte for byte (whitespace, newline, raw ESC)"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn clipboard_result_variants() {
        let r1 = ClipboardResult::Osc52Success;
        assert_eq!(r1, ClipboardResult::Osc52Success);

        let r2 = ClipboardResult::FallbackSuccess(PathBuf::from("/tmp/test"));
        assert_eq!(
            r2,
            ClipboardResult::FallbackSuccess(PathBuf::from("/tmp/test"))
        );

        let r3 = ClipboardResult::Failed("error".to_string());
        assert_eq!(r3, ClipboardResult::Failed("error".to_string()));
    }
}
