//! The room pack's console (UX C17): a read-only window that lists the scenes of the run,
//! what each is doing, who to watch, what to look for, and the relay's lines.
//!
//! It is a [`Hub`] like a writer's pane, served on a socket of its own (`try --pane console`),
//! so a viewer sees it the way it sees any pane and can type nothing into it. Nothing here
//! decides anything: the player tells it what it is doing and it paints that.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use super::mirror::{Hub, Mirror, MirrorConfig, mirror_socket};

/// The console's pane name: the window `rustain try --pane console` shows.
pub const CONSOLE: &str = "console";
const ROWS: usize = 30;
const COLS: usize = 100;
/// The most relay lines the console shows.
const RELAY_LINES: usize = 6;

/// How far one scene of the run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Playing,
    Matched,
    Differs,
}

impl Status {
    const fn word(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Playing => "playing",
            Self::Matched => "matched",
            Self::Differs => "differs",
        }
    }
}

/// One scene's row.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: u8,
    pub name: String,
    pub status: Status,
    pub watch: String,
    /// What the page tells the reader to do, and what to look for.
    pub now: String,
    pub look: String,
}

/// `text` in lines of at most `width` characters, broken between words (a word longer than a
/// line is cut). Nothing is dropped.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word = word;
        while word.chars().count() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let cut: String = word.chars().take(width).collect();
            word = &word[cut.len()..];
            lines.push(cut);
        }
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// The console's text for the rows and relay lines: one string, rows separated by `\n`.
#[must_use]
pub fn paint(title: &str, rows: &[Row], relay: &[String]) -> String {
    let mut text = String::new();
    let _ = writeln!(
        text,
        "{title}{:>width$}",
        "REPLAY: recorded replies",
        width = 78_usize.saturating_sub(title.len())
    );
    text.push('\n');
    let _ = writeln!(text, "{:<4} {:<22} {:<9} Watch", "", "Scene", "Status");
    for row in rows {
        let _ = writeln!(
            text,
            "{:>3}  {:<22} {:<9} {}",
            row.id,
            row.name,
            row.status.word(),
            row.watch
        );
    }
    text.push('\n');
    if let Some(row) = rows.iter().find(|row| row.status == Status::Playing) {
        for line in wrapped(&format!("Now, scene {}: {}", row.id, row.now), COLS - 1) {
            let _ = writeln!(text, "{line}");
        }
        for line in wrapped(&format!("Look for: {}", row.look), COLS - 1) {
            let _ = writeln!(text, "{line}");
        }
        text.push('\n');
    }
    text.push_str("Relay (self-hosted; closed to every key the run did not name)\n");
    let skip = relay.len().saturating_sub(RELAY_LINES);
    for line in &relay[skip..] {
        for part in wrapped(line, COLS - 1).into_iter().take(2) {
            let _ = writeln!(text, "{part}");
        }
    }
    text.push('\n');
    text.push_str("Spend figures are recorded (recorded), not live: this pack asks no model.\n");
    text.push_str("The replay plays by itself; Ctrl-C in the window that started it stops it.\n");
    text
}

/// The console window of a run.
pub struct Console {
    hub: Arc<Hub>,
    _mirror: Mirror,
}

impl Console {
    /// Serve the console under `run_dir/m/console.sock`.
    ///
    /// # Errors
    /// The socket could not be made.
    pub fn open(run_dir: &Path) -> std::io::Result<Self> {
        let hub = Hub::new(ROWS, COLS);
        let mirror = Mirror::serve(
            &mirror_socket(run_dir, CONSOLE),
            Arc::clone(&hub),
            MirrorConfig::default(),
        )?;
        Ok(Self {
            hub,
            _mirror: mirror,
        })
    }

    /// Paint `text` as the whole screen.
    pub fn show(&self, text: &str) {
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        for line in text.lines() {
            bytes.extend_from_slice(line.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        }
        self.hub.feed(&bytes);
    }

    /// The console's screen as plain text.
    #[must_use]
    pub fn text(&self) -> String {
        self.hub.text()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.hub.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u8, status: Status) -> Row {
        Row {
            id,
            name: format!("scene-{id}"),
            status,
            watch: "dev, test".into(),
            now: "do it".into(),
            look: "see it".into(),
        }
    }

    #[test]
    fn the_console_says_replay_names_the_scene_in_play_and_keeps_only_the_newest_relay_lines() {
        let relay: Vec<String> = (0..10).map(|n| format!("relay line {n}")).collect();
        let text = paint(
            "rustain try --room",
            &[row(9, Status::Matched), row(15, Status::Playing)],
            &relay,
        );
        assert!(text.contains("REPLAY: recorded replies"));
        assert!(text.contains("  9  scene-9") && text.contains("matched"));
        assert!(text.contains("Now, scene 15: do it") && text.contains("Look for: see it"));
        assert!(text.contains("relay line 9") && text.contains("relay line 4"));
        assert!(
            !text.contains("relay line 3"),
            "only the newest lines are kept"
        );
        assert!(text.contains("(recorded)"));
    }

    #[test]
    fn a_long_instruction_reaches_the_screen_whole_and_wrapped() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::create_dir(dir.path().join("m")).expect("m");
        let console = Console::open(dir.path()).expect("console");
        let mut playing = row(15, Status::Playing);
        playing.now = "In a second window, start the design instance and pair it with dev. \
            Pearl turns rooms on. Kira says one line, then invites design to auth-flow from \
            the Members block. Pearl reads the invite and accepts, then opens the room."
            .into();
        playing.look = "Pearl's writer starts with rooms off. After she accepts, her room opens \
            on a catch-up card. Kira's room then shows 4 members, you created it."
            .into();
        console.show(&paint("rustain try --room", &[playing], &[]));
        let shown = console
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(shown.contains("then opens the room."), "{shown}");
        assert!(
            shown.contains("shows 4 members, you created it."),
            "{shown}"
        );
    }

    #[test]
    fn a_console_with_nothing_in_play_has_no_now_line() {
        let text = paint("rustain try --room", &[row(9, Status::Waiting)], &[]);
        assert!(!text.contains("Now, scene"));
    }
}
