//! Panes seen by more than their writer (story 26.7, slice 4b): an output-only mirror on
//! a `0600` socket inside the run directory, and the viewer that shows it.
//!
//! # What crosses the socket
//!
//! Never the child's bytes. A [`Hub`] feeds each pane's output to a [`Screen`] and a
//! viewer is sent [`Frame`]s of that screen: sizes, a cursor, and runs of printable text
//! in one of a fixed set of styles. The viewer redraws from the frame with a fixed
//! vocabulary of escape sequences it builds itself (cursor position, erase, colours and
//! attributes). So every control sequence a pane's child writes is consumed by the screen
//! model and none reaches a viewer's terminal: a hostile one can change which characters
//! and styles are on the screen, which the child could print anyway, and cannot set the
//! viewer's title, write its clipboard, switch its modes, ask it a question, or move its
//! cursor outside the frame. The viewer decodes frames strictly and drops control
//! characters again.
//!
//! # Output only
//!
//! The server never reads from a viewer's connection (it shuts the read side at accept)
//! and has no path to the pane's input; the viewer never reads its own keyboard and
//! discards what was typed when it leaves. Nothing a viewer does reaches the pane.
//!
//! # A slow or dead viewer
//!
//! The pane's reader only locks the hub, parses and notifies. Each viewer has a thread of
//! its own that takes the latest frame when it is ready to send one (so a slow viewer
//! skips frames, and nothing queues) and gives up on a write that stalls past a bound.
//! A viewer that connects late is sent the current screen first.

use std::io::{Read, Write as _};
use std::os::fd::RawFd;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use unicode_width::UnicodeWidthChar as _;

use super::screen::{Color, Frame, MAX_FRAME_BYTES, Screen, Style};
use crate::adapters::cli::relay::pair_publish::{bind_socket, peer_uid};

/// A tick of the threads that wait: how soon a stop request is noticed.
const TICK: Duration = Duration::from_millis(100);
const TAG_FRAME: u8 = 1;
const TAG_ENDED: u8 = 2;

fn euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

// ─── the hub ────────────────────────────────────────────────────────────────

struct HubState {
    screen: Screen,
    generation: u64,
    closed: bool,
}

/// What a viewer's thread is told next.
enum Next {
    /// Nothing new within the tick.
    Idle,
    /// The screen as of `generation`.
    Frame(u64, Frame),
    /// The pane ended and its last screen was already sent.
    Closed,
}

/// One pane's screen, fed by its reader and read by its viewers.
pub struct Hub {
    state: Mutex<HubState>,
    changed: Condvar,
    viewers: AtomicUsize,
    accepted: AtomicUsize,
}

impl Hub {
    /// A hub for a pane of `rows` by `cols`.
    #[must_use]
    pub fn new(rows: usize, cols: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HubState {
                screen: Screen::new(rows, cols),
                generation: 0,
                closed: false,
            }),
            changed: Condvar::new(),
            viewers: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
        })
    }

    /// The pane wrote `bytes`. Never waits for a viewer.
    pub fn feed(&self, bytes: &[u8]) {
        {
            let mut state = self.state.lock();
            state.screen.feed(bytes);
            state.generation += 1;
        }
        self.changed.notify_all();
    }

    /// The pane was resized.
    pub fn resize(&self, rows: usize, cols: usize) {
        {
            let mut state = self.state.lock();
            state.screen.resize(rows, cols);
            state.generation += 1;
        }
        self.changed.notify_all();
    }

    /// The pane ended: viewers are sent its last screen and then told so.
    pub fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }

    /// The pane's screen as plain text.
    #[must_use]
    pub fn text(&self) -> String {
        self.state.lock().screen.text()
    }

    /// How many viewers are connected.
    #[must_use]
    pub fn viewers(&self) -> usize {
        self.viewers.load(Ordering::Acquire)
    }

    /// How many viewers have ever been accepted.
    #[must_use]
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Acquire)
    }

    fn next(&self, seen: Option<u64>, wait: Duration) -> Next {
        let mut state = self.state.lock();
        if seen != Some(state.generation) {
            return Next::Frame(state.generation, state.screen.frame());
        }
        if state.closed {
            return Next::Closed;
        }
        let _ = self.changed.wait_for(&mut state, wait);
        if seen != Some(state.generation) {
            Next::Frame(state.generation, state.screen.frame())
        } else if state.closed {
            Next::Closed
        } else {
            Next::Idle
        }
    }
}

// ─── the server ─────────────────────────────────────────────────────────────

/// How a mirror treats its viewers.
#[derive(Clone, Copy, Debug)]
pub struct MirrorConfig {
    /// A write to a viewer that stalls this long ends that viewer, nobody else.
    pub write_timeout: Duration,
    /// The least time between two frames to one viewer.
    pub min_gap: Duration,
    /// How many viewers at once; more are closed at accept.
    pub max_viewers: usize,
}

impl Default for MirrorConfig {
    fn default() -> Self {
        Self {
            write_timeout: Duration::from_secs(2),
            min_gap: Duration::from_millis(30),
            max_viewers: 8,
        }
    }
}

/// The socket a pane's viewers connect to: `<run dir>/m/<actor>.sock`.
#[must_use]
pub fn mirror_socket(run_dir: &Path, actor: &str) -> PathBuf {
    run_dir.join("m").join(format!("{actor}.sock"))
}

/// A listening mirror. Dropping it stops the accept thread and every viewer's thread,
/// and removes the socket.
pub struct Mirror {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    viewers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Mirror {
    /// Listen at `path` (owner-only), showing `hub`.
    ///
    /// # Errors
    /// The socket could not be made, or its thread could not start.
    pub fn serve(path: &Path, hub: Arc<Hub>, config: MirrorConfig) -> std::io::Result<Self> {
        let listener = bind_socket(path, 0o600).map_err(std::io::Error::other)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let viewers = Arc::new(Mutex::new(Vec::new()));
        let accept = {
            let (stop, viewers) = (Arc::clone(&stop), Arc::clone(&viewers));
            std::thread::Builder::new()
                .name("try-mirror".to_owned())
                .spawn(move || accept_loop(&listener, &hub, &stop, &viewers, config))?
        };
        Ok(Self {
            path: path.to_path_buf(),
            stop,
            accept: Some(accept),
            viewers,
        })
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        let handles = std::mem::take(&mut *self.viewers.lock());
        for handle in handles {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn accept_loop(
    listener: &UnixListener,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    viewers: &Arc<Mutex<Vec<JoinHandle<()>>>>,
    config: MirrorConfig,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Only this account's processes; anyone else is closed without a word.
                if peer_uid(&stream).ok() != Some(euid()) || hub.viewers() >= config.max_viewers {
                    continue;
                }
                hub.viewers.fetch_add(1, Ordering::AcqRel);
                hub.accepted.fetch_add(1, Ordering::AcqRel);
                let (hub_for, stop_for) = (Arc::clone(hub), Arc::clone(stop));
                let spawned = std::thread::Builder::new()
                    .name("try-viewer".to_owned())
                    .spawn(move || {
                        serve_viewer(&hub_for, &stream, &stop_for, config);
                        hub_for.viewers.fetch_sub(1, Ordering::AcqRel);
                    });
                match spawned {
                    Ok(handle) => {
                        let mut held = viewers.lock();
                        held.retain(|handle| !handle.is_finished());
                        held.push(handle);
                    }
                    Err(_) => {
                        hub.viewers.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn write_message(stream: &mut &UnixStream, tag: u8, payload: &[u8]) -> std::io::Result<()> {
    let length = u32::try_from(payload.len() + 1)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut message = Vec::with_capacity(payload.len() + 5);
    message.extend(length.to_be_bytes());
    message.push(tag);
    message.extend(payload);
    stream.write_all(&message)
}

fn serve_viewer(hub: &Hub, stream: &UnixStream, stop: &AtomicBool, config: MirrorConfig) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(config.write_timeout));
    // Output only: whatever a viewer sends is never read.
    let _ = stream.shutdown(std::net::Shutdown::Read);
    let mut out = stream;
    let mut seen = None;
    let mut last: Option<Instant> = None;
    while !stop.load(Ordering::Acquire) {
        if let Some(at) = last {
            let gap = config.min_gap.saturating_sub(at.elapsed());
            if !gap.is_zero() {
                std::thread::sleep(gap);
            }
        }
        match hub.next(seen, TICK) {
            Next::Idle => {}
            Next::Frame(generation, frame) => {
                if write_message(&mut out, TAG_FRAME, &frame.encode()).is_err() {
                    return;
                }
                seen = Some(generation);
                last = Some(Instant::now());
            }
            Next::Closed => {
                let _ = write_message(&mut out, TAG_ENDED, &[]);
                return;
            }
        }
    }
}

// ─── the viewer's side of the wire ──────────────────────────────────────────

/// What a viewer receives.
#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// The pane's screen.
    Frame(Frame),
    /// The pane ended.
    Ended,
}

fn parse_message(body: &[u8]) -> Option<Message> {
    match body.split_first()? {
        (&TAG_FRAME, rest) => Frame::decode(rest).map(Message::Frame),
        (&TAG_ENDED, []) => Some(Message::Ended),
        _ => None,
    }
}

fn message_length(header: [u8; 4]) -> Option<usize> {
    let length = u32::from_be_bytes(header) as usize;
    (1..=MAX_FRAME_BYTES + 1)
        .contains(&length)
        .then_some(length)
}

/// Read one message from a blocking reader.
///
/// # Errors
/// The connection ended, or what arrived is not a message.
pub fn read_message(reader: &mut impl Read) -> std::io::Result<Message> {
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut header = [0_u8; 4];
    reader.read_exact(&mut header)?;
    let mut body = vec![0_u8; message_length(header).ok_or_else(bad)?];
    reader.read_exact(&mut body)?;
    parse_message(&body).ok_or_else(bad)
}

async fn read_message_async(stream: &mut tokio::net::UnixStream) -> std::io::Result<Message> {
    use tokio::io::AsyncReadExt as _;
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut header = [0_u8; 4];
    stream.read_exact(&mut header).await?;
    let mut body = vec![0_u8; message_length(header).ok_or_else(bad)?];
    stream.read_exact(&mut body).await?;
    parse_message(&body).ok_or_else(bad)
}

// ─── drawing ────────────────────────────────────────────────────────────────

fn sgr(style: Style, out: &mut String) {
    use std::fmt::Write as _;
    out.push_str("\x1b[0");
    for (bit, code) in [
        (super::screen::BOLD, 1),
        (super::screen::DIM, 2),
        (super::screen::ITALIC, 3),
        (super::screen::UNDERLINE, 4),
        (super::screen::REVERSE, 7),
        (super::screen::STRIKE, 9),
    ] {
        if style.flags & bit != 0 {
            let _ = write!(out, ";{code}");
        }
    }
    for (color, base) in [(style.fg, 38), (style.bg, 48)] {
        match color {
            Color::Default => {}
            Color::Indexed(index) => {
                let _ = write!(out, ";{base};5;{index}");
            }
            Color::Rgb(r, g, b) => {
                let _ = write!(out, ";{base};2;{r};{g};{b}");
            }
        }
    }
    out.push('m');
}

/// The escape sequences that draw `frame` on a terminal of `rows` by `cols`, with a
/// one-line note on the last row when there is room for it. Everything that is not text is
/// built here from numbers: cursor position, erase, attributes and colours.
#[must_use]
pub fn render(frame: &Frame, rows: usize, cols: usize, label: &str) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = String::from("\x1b[?25l");
    let shown = usize::from(frame.rows).min(rows);
    for (index, line) in frame.lines.iter().take(shown).enumerate() {
        // Position, erase, then write: a row that fills the width leaves the cursor on the
        // last column, and an erase after it would remove that cell.
        let _ = write!(out, "\x1b[{};1H\x1b[0m\x1b[K", index + 1);
        let mut used = 0;
        'line: for run in line {
            sgr(run.style, &mut out);
            for ch in run.text.chars() {
                let width = ch.width().unwrap_or(0);
                if used + width > cols {
                    break 'line;
                }
                used += width;
                out.push(ch);
            }
        }
        out.push_str("\x1b[0m");
    }
    for index in shown..rows {
        let _ = write!(out, "\x1b[{};1H\x1b[0m\x1b[K", index + 1);
    }
    if rows > shown {
        let note: String = label
            .chars()
            .filter(|ch| !ch.is_control())
            .scan(0, |used, ch| {
                *used += ch.width().unwrap_or(0);
                (*used <= cols).then_some(ch)
            })
            .collect();
        let _ = write!(out, "\x1b[{rows};1H\x1b[0;7m{note}\x1b[0m");
    }
    let (row, col) = (usize::from(frame.cursor_row), usize::from(frame.cursor_col));
    if frame.cursor_visible && row < shown && col < cols {
        let _ = write!(out, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1);
    }
    out.into_bytes()
}

// ─── the viewer's terminal ──────────────────────────────────────────────────

fn write_fd(fd: RawFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a valid slice for the whole call.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written <= 0 {
            return;
        }
        bytes = &bytes[written as usize..];
    }
}

/// Puts a terminal in the state a read-only view needs and puts it back, whatever way the
/// viewer ends: dropped on return, on error, on a signal handled by the caller, and on a
/// panic that unwinds. Keys typed meanwhile are never read and are discarded on leaving.
pub struct TerminalGuard {
    output: RawFd,
    input: Option<(RawFd, libc::termios)>,
}

impl TerminalGuard {
    /// Enter: the alternate screen, no cursor, and an input side that does not echo what
    /// is typed (so it cannot disturb the picture). Interrupt keys still work.
    ///
    /// # Errors
    /// The terminal's modes could not be read or set.
    pub fn enter(output: RawFd, input: RawFd) -> std::io::Result<Self> {
        let mut saved = None;
        // SAFETY: `isatty` only inspects a descriptor.
        if unsafe { libc::isatty(input) } == 1 {
            // SAFETY: an all-zero `termios` is a valid out-parameter for `tcgetattr`.
            let mut modes: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `modes` is valid for writes.
            if unsafe { libc::tcgetattr(input, &mut modes) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let original = modes;
            modes.c_lflag &= !(libc::ECHO | libc::ICANON);
            // Ctrl-Z would stop the viewer with the terminal still changed.
            modes.c_cc[libc::VSUSP] = 0;
            modes.c_cc[libc::VMIN] = 1;
            modes.c_cc[libc::VTIME] = 0;
            // SAFETY: `modes` is a valid, initialised `termios`.
            if unsafe { libc::tcsetattr(input, libc::TCSANOW, &modes) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            saved = Some((input, original));
        }
        write_fd(output, b"\x1b[?1049h\x1b[?25l\x1b[2J");
        Ok(Self {
            output,
            input: saved,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        write_fd(self.output, b"\x1b[0m\x1b[?25h\x1b[?1049l");
        if let Some((input, original)) = &self.input {
            // SAFETY: the descriptor was a terminal when it was saved; `original` is the
            // `termios` read from it. Typed-ahead keys are thrown away first.
            unsafe {
                libc::tcflush(*input, libc::TCIFLUSH);
                libc::tcsetattr(*input, libc::TCSANOW, original);
            }
        }
    }
}

fn terminal_size(fd: RawFd) -> (usize, usize) {
    // SAFETY: an all-zero `winsize` is a valid out-parameter.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `size` is valid for writes.
    let known = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
    if known && size.ws_row >= 2 && size.ws_col >= 2 {
        (usize::from(size.ws_row), usize::from(size.ws_col))
    } else {
        (24, 80)
    }
}

// ─── finding and showing a pane ─────────────────────────────────────────────

/// A pane's name as the viewer accepts it: a lowercase letter, then lowercase letters and
/// digits, at most eight.
pub(super) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 8
        && chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// A run directory's name: `rustain-try-` and twelve hexadecimal characters.
fn is_run_dir(name: &str) -> bool {
    name.strip_prefix("rustain-try-")
        .is_some_and(|id| id.len() == 12 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// The live run that has a pane called `actor`: a connection to its mirror.
fn find_live(root: &Path, actor: &str) -> Result<UnixStream, String> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if !is_run_dir(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let socket = mirror_socket(&entry.path(), actor);
            let ours = std::fs::symlink_metadata(&socket).is_ok_and(|meta| {
                meta.file_type().is_socket() && meta.uid() == euid() && meta.mode() & 0o077 == 0
            });
            if !ours {
                continue;
            }
            // A socket left by a run that is gone refuses the connection: not live.
            if let Ok(stream) = UnixStream::connect(&socket)
                && peer_uid(&stream).ok() == Some(euid())
            {
                found.push(stream);
            }
        }
    }
    match found.len() {
        0 => Err(format!(
            "No try run is live with a pane named {actor}, so nothing was changed."
        )),
        1 => Ok(found.remove(0)),
        _ => Err(format!(
            "More than one try run is live with a pane named {actor}, so none was chosen and \
             nothing was changed."
        )),
    }
}

/// The directory runs are made in, for a viewer: the same rule as the run's own.
fn runtime_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || PathBuf::from(format!("/run/user/{}", euid())),
            PathBuf::from,
        )
}

/// Show the pane called `actor` of the live run, read-only, until it ends or the viewer
/// is interrupted. `Ok` when the viewer left cleanly, whatever the reason; `Err` with one
/// sentence when it could not start.
///
/// # Errors
/// The name is not a pane name, there is no terminal, or no (or more than one) run is live.
pub async fn view(actor: &str) -> Result<(), String> {
    if !valid_name(actor) {
        return Err(
            "A pane name is one to eight lowercase letters or digits, starting with a letter."
                .to_owned(),
        );
    }
    // SAFETY: `isatty` only inspects a descriptor.
    if unsafe { libc::isatty(1) } != 1 {
        return Err("The pane viewer needs a terminal on its output.".to_owned());
    }
    let stream = find_live(&runtime_root(), actor)?;
    show(stream, actor, 1, 0).await
}

async fn show(stream: UnixStream, actor: &str, output: RawFd, input: RawFd) -> Result<(), String> {
    use tokio::signal::unix::{SignalKind, signal};
    let failed = |error: std::io::Error| format!("The pane viewer could not start: {error}.");
    stream.set_nonblocking(true).map_err(failed)?;
    let mut stream = tokio::net::UnixStream::from_std(stream).map_err(failed)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(failed)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
    let mut hangup = signal(SignalKind::hangup()).map_err(failed)?;
    let mut quit = signal(SignalKind::quit()).map_err(failed)?;
    let mut resized = signal(SignalKind::window_change()).map_err(failed)?;
    let label = format!(" read-only view of {actor} - Ctrl-C leaves ");
    let guard = TerminalGuard::enter(output, input).map_err(failed)?;
    let mut last: Option<Frame> = None;
    let paint = |frame: &Frame| {
        let (rows, cols) = terminal_size(output);
        write_fd(output, &render(frame, rows, cols, &label));
    };
    let ending = 'view: loop {
        // One read lives across a resize: dropping it would lose the bytes of a message it
        // had half read, and the next read would start in the middle of a frame.
        let mut reading = std::pin::pin!(read_message_async(&mut stream));
        let message = loop {
            tokio::select! {
                message = &mut reading => break message,
                _ = resized.recv() => {
                    if let Some(frame) = &last {
                        paint(frame);
                    }
                }
                _ = interrupt.recv() => break 'view "",
                _ = terminate.recv() => break 'view "",
                _ = hangup.recv() => break 'view "",
                _ = quit.recv() => break 'view "",
            }
        };
        match message {
            Ok(Message::Frame(frame)) => {
                paint(&frame);
                last = Some(frame);
            }
            Ok(Message::Ended) => break "The pane ended.",
            Err(_) => break "The run closed the pane.",
        }
    };
    // The terminal is back as it was before anything is said.
    drop(guard);
    if !ending.is_empty() {
        println!("{ending}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;

    use super::*;

    fn frame_text(frame: &Frame) -> String {
        frame
            .lines
            .iter()
            .map(|line| line.iter().map(|run| run.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn socket_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("dir")
    }

    /// The next frame whose text satisfies `wanted`, within a bound.
    fn read_until(stream: &mut UnixStream, wanted: impl Fn(&str) -> bool) -> Frame {
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        loop {
            match read_message(stream).expect("a message in time") {
                Message::Frame(frame) if wanted(&frame_text(&frame)) => return frame,
                Message::Frame(_) => {}
                Message::Ended => panic!("the pane ended first"),
            }
        }
    }

    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_late_viewer_is_repainted_from_the_current_screen_and_follows_what_comes() {
        let dir = socket_dir();
        let hub = Hub::new(5, 20);
        hub.feed(b"hello\r\n");
        let path = dir.path().join("hq.sock");
        let _mirror =
            Mirror::serve(&path, Arc::clone(&hub), MirrorConfig::default()).expect("serve");
        assert_eq!(
            std::fs::metadata(&path).expect("socket").mode() & 0o777,
            0o600
        );
        let mut early = UnixStream::connect(&path).expect("connect");
        read_until(&mut early, |text| text.contains("hello"));
        hub.feed(b"world");
        // A viewer that arrives now is sent both lines at once.
        let mut late = UnixStream::connect(&path).expect("connect");
        let frame = read_until(&mut late, |text| text.contains("hello"));
        assert!(
            frame_text(&frame).contains("world"),
            "{}",
            frame_text(&frame)
        );
        read_until(&mut early, |text| text.contains("world"));
        hub.close();
        assert_eq!(read_message(&mut late).ok(), Some(Message::Ended));
    }

    #[test]
    fn a_stalled_or_dead_viewer_never_delays_the_pane_and_is_given_up() {
        let dir = socket_dir();
        let hub = Hub::new(24, 200);
        let path = dir.path().join("srv.sock");
        let config = MirrorConfig {
            write_timeout: Duration::from_millis(200),
            min_gap: Duration::ZERO,
            max_viewers: 8,
        };
        let _mirror = Mirror::serve(&path, Arc::clone(&hub), config).expect("serve");
        // Feed screens until every viewer is gone; the longest single feed is the delay
        // the pane suffered.
        let line = "x".repeat(190);
        let mut round = 0_u64;
        let mut feed_until_none = || {
            let mut longest = Duration::ZERO;
            let deadline = Instant::now() + Duration::from_secs(60);
            while hub.viewers() > 0 {
                assert!(Instant::now() < deadline, "a viewer was never given up");
                let started = Instant::now();
                hub.feed(format!("\x1b[H{round} {line}\r\n").as_bytes());
                longest = longest.max(started.elapsed());
                round += 1;
                std::thread::yield_now();
            }
            longest
        };
        // A viewer that is gone as soon as it connected.
        drop(UnixStream::connect(&path).expect("connect"));
        eventually("the dead viewer to be accepted", || hub.accepted() == 1);
        let dead = feed_until_none();
        // A viewer that connects and never reads.
        let stalled = UnixStream::connect(&path).expect("connect");
        eventually("the stalled viewer to be accepted", || hub.accepted() == 2);
        assert_eq!(
            hub.viewers(),
            1,
            "the stalled viewer is held until it times out"
        );
        let slow = feed_until_none();
        for longest in [dead, slow] {
            assert!(
                longest < Duration::from_millis(500),
                "a feed waited {longest:?} for a viewer"
            );
        }
        drop(stalled);
    }

    #[test]
    fn what_a_viewer_sends_is_never_read() {
        let dir = socket_dir();
        let hub = Hub::new(3, 10);
        let path = dir.path().join("hq.sock");
        let _mirror =
            Mirror::serve(&path, Arc::clone(&hub), MirrorConfig::default()).expect("serve");
        let mut viewer = UnixStream::connect(&path).expect("connect");
        read_until(&mut viewer, |_| true);
        // The server shut its read side; a write may or may not be refused, and in no case
        // does it come out anywhere: the hub has no input, and the viewer sees only frames.
        let _ = viewer.write_all(b"rm -rf everything\r");
        hub.feed(b"still here");
        read_until(&mut viewer, |text| text.contains("still here"));
        assert!(!hub.text().contains("rm -rf"));
    }

    #[test]
    fn only_the_fixed_vocabulary_ever_reaches_a_viewers_terminal() {
        let mut screen = Screen::new(4, 30);
        screen.feed(
            b"\x1b]52;c;aGFjaw==\x07\x1b]0;title\x07\x1b[?1000h\x1b[6n\x1b[1;38;2;9;8;7mcolour\x1b[0m \
              \x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ \x1b[31;44mpair",
        );
        let bytes = render(&screen.frame(), 6, 40, " note ");
        let text = String::from_utf8(bytes).expect("only ASCII and UTF-8 text");
        let mut chars = text.chars().peekable();
        let mut printed = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                assert_eq!(
                    chars.next(),
                    Some('['),
                    "an escape that is not a CSI: {text:?}"
                );
                let mut parameters = String::new();
                let final_byte = loop {
                    let next = chars.next().expect("a final byte");
                    if next.is_ascii_digit() || next == ';' || next == '?' {
                        parameters.push(next);
                    } else {
                        break next;
                    }
                };
                assert!(
                    matches!(final_byte, 'H' | 'm' | 'K' | 'h' | 'l'),
                    "final byte {final_byte:?} after {parameters:?}"
                );
            } else {
                assert!(!ch.is_control(), "a control character reached the terminal");
                printed.push(ch);
            }
        }
        assert!(printed.contains("colour") && printed.contains("link"));
        assert!(!printed.contains("aGFjaw") && !printed.contains("title"));
    }

    #[test]
    fn a_row_that_fills_the_width_keeps_its_last_cell_on_the_viewers_terminal() {
        let mut pane = Screen::new(3, 10);
        pane.feed(b"0123456789\r\n\x1b[7m status 9\x1b[0m");
        let mut viewer = Screen::new(3, 10);
        viewer.feed(&render(&pane.frame(), 3, 10, ""));
        assert_eq!(viewer.text(), pane.text());
        assert!(viewer.text().starts_with("0123456789\n"));
    }

    #[test]
    fn a_frame_is_cropped_to_the_viewers_terminal() {
        let mut screen = Screen::new(5, 20);
        screen.feed(b"0123456789ABCDEFGHIJ");
        let wide = String::from_utf8(render(&screen.frame(), 8, 40, "view")).expect("text");
        assert!(wide.contains("0123456789ABCDEFGHIJ") && wide.contains("view"));
        let narrow = String::from_utf8(render(&screen.frame(), 3, 10, "view")).expect("text");
        assert!(narrow.contains("0123456789") && !narrow.contains('A'));
        assert!(!narrow.contains("view"), "no room for the note");
    }

    #[test]
    fn the_terminal_is_put_back_and_typed_keys_are_thrown_away_on_every_leaving() {
        use super::super::pty::open_pty;
        let (master, slave) = open_pty(24, 80).expect("a pseudo-terminal");
        let (master, slave) = (master.as_raw_fd(), slave.as_raw_fd());
        let modes = |fd: RawFd| {
            // SAFETY: an all-zero `termios` is a valid out-parameter.
            let mut modes: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `modes` is valid for writes.
            assert_eq!(unsafe { libc::tcgetattr(fd, &mut modes) }, 0);
            modes.c_lflag & (libc::ECHO | libc::ICANON)
        };
        let waiting = |fd: RawFd| {
            let mut count: libc::c_int = 0;
            // SAFETY: `count` is valid for writes.
            assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut count) }, 0);
            count
        };
        let read_master = || {
            let mut poll = libc::pollfd {
                fd: master,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut text = Vec::new();
            // SAFETY: `poll` is one valid `pollfd`.
            while unsafe { libc::poll(&mut poll, 1, 500) } > 0 {
                let mut buffer = [0_u8; 256];
                // SAFETY: `buffer` is valid for its length.
                let count = unsafe { libc::read(master, buffer.as_mut_ptr().cast(), buffer.len()) };
                if count <= 0 {
                    break;
                }
                text.extend(&buffer[..count as usize]);
            }
            String::from_utf8_lossy(&text).into_owned()
        };
        let before = modes(slave);
        assert_ne!(before, 0, "the terminal starts in its usual mode");
        {
            let _guard = TerminalGuard::enter(slave, slave).expect("enter");
            assert_eq!(modes(slave), 0, "no echo, no line editing while viewing");
            // SAFETY: an all-zero `termios` is a valid out-parameter.
            let mut viewing: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `viewing` is valid for writes.
            assert_eq!(unsafe { libc::tcgetattr(slave, &mut viewing) }, 0);
            assert_eq!(
                viewing.c_cc[libc::VSUSP],
                0,
                "Ctrl-Z must not stop the viewer"
            );
            assert!(read_master().contains("\x1b[?1049h"));
            write_fd(master, b"typed ahead");
            eventually("the typed keys to arrive", || waiting(slave) > 0);
        }
        let left = read_master();
        assert!(
            left.contains("\x1b[?1049l") && left.contains("\x1b[?25h"),
            "{left:?}"
        );
        assert_eq!(modes(slave), before, "the terminal's modes are back");
        assert_eq!(
            waiting(slave),
            0,
            "what was typed was discarded, not left for the shell"
        );
    }

    #[test]
    fn a_pane_name_and_a_run_directory_are_checked_strictly() {
        assert!(valid_name("hq") && valid_name("srv") && valid_name("a1b2c3d4"));
        for bad in ["", "Hq", "1a", "toolongname", "a/b", "../x", "a b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(is_run_dir("rustain-try-0123456789ab"));
        for bad in [
            "rustain-try-",
            "rustain-try-xyz",
            "rustain-try-0123456789abc",
            "other",
        ] {
            assert!(!is_run_dir(bad), "{bad:?}");
        }
    }

    /// A socket file no process listens on, made without ever listening. (Binding a listener
    /// and dropping it is not the same: a concurrent test that forks holds a copy of the
    /// descriptor until its `exec`, so for that window the "dead" socket still accepts.)
    fn leave_a_socket_file_nobody_listens_on(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{FromRawFd, OwnedFd};
        // SAFETY: socket(2) and bind(2) on a descriptor owned here (closed when `_owned`
        // drops), with a fully initialised, NUL-terminated `sockaddr_un`.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "socket");
            let _owned = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = path.as_os_str().as_bytes();
            assert!(bytes.len() < address.sun_path.len(), "path fits sun_path");
            for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
                *slot = *byte as libc::c_char;
            }
            let bound = libc::bind(
                fd,
                std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            );
            assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
        }
    }

    #[test]
    fn no_live_run_is_one_sentence_and_a_dead_socket_is_not_a_live_run() {
        let root = socket_dir();
        let error = find_live(root.path(), "hq").expect_err("refused");
        assert!(error.starts_with("No try run is live") && error.matches('.').count() == 1);
        // A socket file nobody listens on belongs to a run that is gone.
        let run = root.path().join("rustain-try-0123456789ab");
        std::fs::create_dir_all(run.join("m")).expect("dirs");
        let socket = mirror_socket(&run, "hq");
        leave_a_socket_file_nobody_listens_on(&socket);
        std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .expect("mode");
        assert!(find_live(root.path(), "hq").is_err());
    }
}
