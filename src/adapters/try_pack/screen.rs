//! A small terminal screen model for the try-it pack's panes (story 26.7, slice 4b).
//!
//! A pane's child writes terminal control sequences. [`Screen`] reads them the way a
//! terminal does and keeps only what a terminal would show: a grid of cells (a character
//! and a style), the cursor and whether it is visible. Nothing else survives: titles,
//! clipboard writes, mouse and keyboard modes, queries, charset changes, hyperlinks and
//! every string sequence are consumed and dropped, and the model never answers a query,
//! because nothing here writes to the child. What a viewer is later shown is built from the
//! grid ([`Frame`]), so a hostile sequence can change which characters and which of a
//! fixed set of styles appear, and nothing the child could not already print.
//!
//! This is a subset on purpose: cursor movement, erase, insert and delete, scroll regions,
//! the alternate screen, SGR colours and attributes, UTF-8 and wide characters. The
//! repository has no terminal-emulation crate, and none is added.

use unicode_width::UnicodeWidthChar as _;

/// The largest screen a pane may have, in either direction.
pub const MAX_DIMENSION: usize = 500;

/// The most cells a pane may have, rows times columns. A frame with a style on every cell
/// takes about sixteen bytes a cell, so this keeps the worst frame under
/// [`MAX_FRAME_BYTES`].
pub const MAX_CELLS: usize = 1 << 16;

/// `rows` by `cols`, each clamped to `2..=`[`MAX_DIMENSION`], the columns further to what
/// [`MAX_CELLS`] allows for that many rows.
fn bounded(rows: usize, cols: usize) -> (usize, usize) {
    let rows = rows.clamp(2, MAX_DIMENSION);
    let cols = cols.clamp(2, MAX_DIMENSION).min(MAX_CELLS / rows).max(2);
    (rows, cols)
}

/// A colour: the terminal's own default, one of 256 palette entries, or a true colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    /// Whatever the viewer's terminal uses.
    #[default]
    Default,
    /// A palette entry (`0..=15` are the standard and bright colours).
    Indexed(u8),
    /// A true colour.
    Rgb(u8, u8, u8),
}

/// Bold.
pub const BOLD: u8 = 1;
/// Dim.
pub const DIM: u8 = 2;
/// Italic.
pub const ITALIC: u8 = 4;
/// Underline.
pub const UNDERLINE: u8 = 8;
/// Reverse video.
pub const REVERSE: u8 = 16;
/// Strike-through.
pub const STRIKE: u8 = 32;
/// Every attribute this model knows.
pub const KNOWN_FLAGS: u8 = BOLD | DIM | ITALIC | UNDERLINE | REVERSE | STRIKE;

/// What a cell looks like besides its character.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// Foreground.
    pub fg: Color,
    /// Background.
    pub bg: Color,
    /// A set of the attribute bits above.
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    ch: char,
    style: Style,
    /// The right half of a wide character: drawn by the cell on its left.
    tail: bool,
}

impl Cell {
    const BLANK: Self = Self {
        ch: ' ',
        style: Style {
            fg: Color::Default,
            bg: Color::Default,
            flags: 0,
        },
        tail: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// After `ESC` and an intermediate byte (a charset designation): one final byte.
    EscapeIntermediate,
    Csi,
    /// A string sequence, to be consumed up to its terminator: `true` for OSC, which a
    /// BEL also ends.
    Text(bool),
    /// `ESC` inside a string sequence: `\` ends it.
    TextEscape(bool),
}

/// The most parameters a control sequence keeps; the rest are dropped.
const MAX_PARAMS: usize = 16;

/// A terminal screen fed with a child's output.
#[derive(Clone, Debug)]
pub struct Screen {
    rows: usize,
    cols: usize,
    primary: Vec<Cell>,
    alternate: Vec<Cell>,
    on_alternate: bool,
    row: usize,
    col: usize,
    pending_wrap: bool,
    pen: Style,
    saved: (usize, usize, Style),
    top: usize,
    bottom: usize,
    cursor_visible: bool,
    state: State,
    params: Vec<u16>,
    current: Option<u16>,
    private: bool,
    intermediate: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
}

impl Screen {
    /// A blank screen of `rows` by `cols` (each clamped to `2..=`[`MAX_DIMENSION`], and
    /// their product to [`MAX_CELLS`]).
    #[must_use]
    pub fn new(rows: usize, cols: usize) -> Self {
        let (rows, cols) = bounded(rows, cols);
        Self {
            rows,
            cols,
            primary: vec![Cell::BLANK; rows * cols],
            alternate: vec![Cell::BLANK; rows * cols],
            on_alternate: false,
            row: 0,
            col: 0,
            pending_wrap: false,
            pen: Style::default(),
            saved: (0, 0, Style::default()),
            top: 0,
            bottom: rows - 1,
            cursor_visible: true,
            state: State::Ground,
            params: Vec::new(),
            current: None,
            private: false,
            intermediate: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
        }
    }

    /// Rows.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Columns.
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Change the size, keeping what fits of both screens. The scroll region is reset.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        let (rows, cols) = bounded(rows, cols);
        let carry = |old: &[Cell], old_rows: usize, old_cols: usize| {
            let mut grid = vec![Cell::BLANK; rows * cols];
            for row in 0..rows.min(old_rows) {
                for col in 0..cols.min(old_cols) {
                    grid[row * cols + col] = old[row * old_cols + col];
                }
                // A wide character cut in half (its head is the last column kept, its
                // tail the first one dropped) leaves nothing of itself behind.
                if cols < old_cols && old[row * old_cols + cols].tail {
                    grid[row * cols + cols - 1] = Cell::BLANK;
                }
            }
            grid
        };
        self.primary = carry(&self.primary, self.rows, self.cols);
        self.alternate = carry(&self.alternate, self.rows, self.cols);
        self.rows = rows;
        self.cols = cols;
        self.row = self.row.min(rows - 1);
        self.col = self.col.min(cols - 1);
        self.pending_wrap = false;
        self.top = 0;
        self.bottom = rows - 1;
    }

    /// Read `bytes` of the child's output.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.step(byte);
        }
    }

    // ─── the parser ─────────────────────────────────────────────────────────

    fn step(&mut self, byte: u8) {
        match self.state {
            State::Ground => self.ground(byte),
            State::Escape => self.escape(byte),
            State::EscapeIntermediate => match byte {
                0x20..=0x2f => {}
                0x1b => self.state = State::Escape,
                _ => self.state = State::Ground,
            },
            State::Csi => self.csi_byte(byte),
            State::Text(osc) => match byte {
                0x07 if osc => self.state = State::Ground,
                0x18 | 0x1a => self.state = State::Ground,
                0x1b => self.state = State::TextEscape(osc),
                _ => {}
            },
            State::TextEscape(osc) => match byte {
                b'\\' => self.state = State::Ground,
                0x1b => self.state = State::TextEscape(osc),
                // Anything else was the start of a new sequence, not the end of the string.
                _ => {
                    self.state = State::Escape;
                    self.escape(byte);
                }
            },
        }
    }

    fn ground(&mut self, byte: u8) {
        match byte {
            0x1b => {
                self.utf8_need = 0;
                self.state = State::Escape;
            }
            0x00..=0x1f => {
                self.utf8_need = 0;
                match byte {
                    0x08 => {
                        self.col = self.col.saturating_sub(1);
                        self.pending_wrap = false;
                    }
                    0x09 => {
                        self.col = ((self.col / 8 + 1) * 8).min(self.cols - 1);
                        self.pending_wrap = false;
                    }
                    0x0a..=0x0c => self.line_feed(),
                    0x0d => {
                        self.col = 0;
                        self.pending_wrap = false;
                    }
                    _ => {}
                }
            }
            0x7f => {}
            _ => self.text_byte(byte),
        }
    }

    fn text_byte(&mut self, byte: u8) {
        if byte < 0x80 {
            if self.utf8_need > 0 {
                self.utf8_need = 0;
                self.print('\u{fffd}');
            }
            self.print(char::from(byte));
            return;
        }
        if self.utf8_need == 0 {
            let need = match byte {
                0xc2..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf4 => 3,
                _ => {
                    self.print('\u{fffd}');
                    return;
                }
            };
            self.utf8[0] = byte;
            self.utf8_len = 1;
            self.utf8_need = need;
        } else if byte & 0xc0 == 0x80 {
            self.utf8[self.utf8_len] = byte;
            self.utf8_len += 1;
            self.utf8_need -= 1;
            if self.utf8_need == 0 {
                let decoded = std::str::from_utf8(&self.utf8[..self.utf8_len])
                    .ok()
                    .and_then(|text| text.chars().next());
                self.print(decoded.unwrap_or('\u{fffd}'));
            }
        } else {
            self.utf8_need = 0;
            self.print('\u{fffd}');
            self.text_byte(byte);
        }
    }

    fn escape(&mut self, byte: u8) {
        self.state = State::Ground;
        match byte {
            b'[' => {
                self.params.clear();
                self.current = None;
                self.private = false;
                self.intermediate = false;
                self.state = State::Csi;
            }
            b']' => self.state = State::Text(true),
            b'P' | b'X' | b'^' | b'_' => self.state = State::Text(false),
            0x20..=0x2f => self.state = State::EscapeIntermediate,
            0x1b => self.state = State::Escape,
            b'7' => self.saved = (self.row, self.col, self.pen),
            b'8' => self.restore_cursor(),
            b'D' => self.line_feed(),
            b'E' => {
                self.col = 0;
                self.line_feed();
            }
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            _ => {}
        }
    }

    fn csi_byte(&mut self, byte: u8) {
        match byte {
            b'0'..=b'9' => {
                let digit = u16::from(byte - b'0');
                let value = self.current.unwrap_or(0);
                self.current = Some(value.saturating_mul(10).saturating_add(digit));
            }
            b';' | b':' => self.push_param(),
            b'<'..=b'?' => self.private = true,
            0x20..=0x2f => self.intermediate = true,
            0x40..=0x7e => {
                self.push_param_if_any();
                self.state = State::Ground;
                if !self.intermediate {
                    self.dispatch(byte);
                }
            }
            0x1b => self.state = State::Escape,
            0x18 | 0x1a => self.state = State::Ground,
            _ => {}
        }
    }

    fn push_param(&mut self) {
        if self.params.len() < MAX_PARAMS {
            self.params.push(self.current.unwrap_or(0));
        }
        self.current = None;
    }

    fn push_param_if_any(&mut self) {
        if self.current.is_some() || !self.params.is_empty() {
            self.push_param();
        }
    }

    /// Parameter `index`, or `default` when absent.
    fn arg(&self, index: usize, default: usize) -> usize {
        self.params
            .get(index)
            .map_or(default, |value| usize::from(*value))
    }

    /// Parameter `index` as a count: absent or zero is one.
    fn count(&self, index: usize) -> usize {
        self.arg(index, 1).max(1)
    }

    fn dispatch(&mut self, final_byte: u8) {
        if self.private {
            if matches!(final_byte, b'h' | b'l') {
                let on = final_byte == b'h';
                for mode in self.params.clone() {
                    self.private_mode(mode, on);
                }
            }
            return;
        }
        match final_byte {
            b'A' => {
                let limit = if self.row >= self.top { self.top } else { 0 };
                self.row = self.row.saturating_sub(self.count(0)).max(limit);
                self.pending_wrap = false;
            }
            b'B' | b'e' => {
                let limit = if self.row <= self.bottom {
                    self.bottom
                } else {
                    self.rows - 1
                };
                self.row = (self.row + self.count(0)).min(limit);
                self.pending_wrap = false;
            }
            b'C' | b'a' => {
                self.col = (self.col + self.count(0)).min(self.cols - 1);
                self.pending_wrap = false;
            }
            b'D' => {
                self.col = self.col.saturating_sub(self.count(0));
                self.pending_wrap = false;
            }
            b'E' => {
                self.row = (self.row + self.count(0)).min(self.rows - 1);
                self.col = 0;
                self.pending_wrap = false;
            }
            b'F' => {
                self.row = self.row.saturating_sub(self.count(0));
                self.col = 0;
                self.pending_wrap = false;
            }
            b'G' | b'`' => {
                self.col = (self.count(0) - 1).min(self.cols - 1);
                self.pending_wrap = false;
            }
            b'H' | b'f' => {
                self.row = (self.count(0) - 1).min(self.rows - 1);
                self.col = (self.count(1) - 1).min(self.cols - 1);
                self.pending_wrap = false;
            }
            b'd' => {
                self.row = (self.count(0) - 1).min(self.rows - 1);
                self.pending_wrap = false;
            }
            b'J' => self.erase_display(self.arg(0, 0)),
            b'K' => self.erase_line(self.arg(0, 0)),
            b'L' => self.insert_lines(self.count(0)),
            b'M' => self.delete_lines(self.count(0)),
            b'@' => self.insert_chars(self.count(0)),
            b'P' => self.delete_chars(self.count(0)),
            b'X' => self.erase_chars(self.count(0)),
            b'S' => self.scroll_up(self.count(0)),
            b'T' => self.scroll_down(self.count(0)),
            b'r' => self.set_region(),
            b'm' => self.sgr(),
            b's' => self.saved = (self.row, self.col, self.pen),
            b'u' => self.restore_cursor(),
            _ => {}
        }
    }

    fn private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            25 => self.cursor_visible = on,
            47 | 1047 => self.switch_screen(on, false),
            1049 => {
                if on {
                    self.saved = (self.row, self.col, self.pen);
                }
                self.switch_screen(on, true);
                if !on {
                    self.restore_cursor();
                }
            }
            _ => {}
        }
    }

    fn switch_screen(&mut self, alternate: bool, clear_on_enter: bool) {
        if alternate == self.on_alternate {
            return;
        }
        self.on_alternate = alternate;
        if alternate && clear_on_enter {
            self.alternate.fill(Cell::BLANK);
        }
        self.pending_wrap = false;
    }

    fn restore_cursor(&mut self) {
        let (row, col, pen) = self.saved;
        self.row = row.min(self.rows - 1);
        self.col = col.min(self.cols - 1);
        self.pen = pen;
        self.pending_wrap = false;
    }

    fn reset(&mut self) {
        let (rows, cols) = (self.rows, self.cols);
        *self = Self::new(rows, cols);
    }

    fn sgr(&mut self) {
        if self.params.is_empty() {
            self.pen = Style::default();
            return;
        }
        let params = self.params.clone();
        let channel = |value: Option<&u16>| value.map(|value| (*value).min(255) as u8);
        let mut at = 0;
        while at < params.len() {
            let code = params[at];
            match code {
                0 => self.pen = Style::default(),
                1 => self.pen.flags |= BOLD,
                2 => self.pen.flags |= DIM,
                3 => self.pen.flags |= ITALIC,
                4 => self.pen.flags |= UNDERLINE,
                7 => self.pen.flags |= REVERSE,
                9 => self.pen.flags |= STRIKE,
                22 => self.pen.flags &= !(BOLD | DIM),
                23 => self.pen.flags &= !ITALIC,
                24 => self.pen.flags &= !UNDERLINE,
                27 => self.pen.flags &= !REVERSE,
                29 => self.pen.flags &= !STRIKE,
                30..=37 => self.pen.fg = Color::Indexed((code - 30) as u8),
                90..=97 => self.pen.fg = Color::Indexed((code - 90 + 8) as u8),
                39 => self.pen.fg = Color::Default,
                40..=47 => self.pen.bg = Color::Indexed((code - 40) as u8),
                100..=107 => self.pen.bg = Color::Indexed((code - 100 + 8) as u8),
                49 => self.pen.bg = Color::Default,
                38 | 48 => {
                    let color = match params.get(at + 1) {
                        Some(5) => {
                            let color = channel(params.get(at + 2)).map(Color::Indexed);
                            at += 2;
                            color
                        }
                        Some(2) => {
                            let rgb = (
                                channel(params.get(at + 2)),
                                channel(params.get(at + 3)),
                                channel(params.get(at + 4)),
                            );
                            at += 4;
                            match rgb {
                                (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(color) = color {
                        if code == 38 {
                            self.pen.fg = color;
                        } else {
                            self.pen.bg = color;
                        }
                    }
                }
                _ => {}
            }
            at += 1;
        }
    }

    // ─── the grid ───────────────────────────────────────────────────────────

    fn grid(&self) -> &[Cell] {
        if self.on_alternate {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn grid_mut(&mut self) -> &mut [Cell] {
        if self.on_alternate {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn print(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        let width = ch.width().unwrap_or(0);
        if width == 0 {
            return;
        }
        let cols = self.cols;
        if self.pending_wrap {
            self.col = 0;
            self.line_feed();
            self.pending_wrap = false;
        }
        if width == 2 && self.col + 1 >= cols {
            let (row, col) = (self.row, self.col);
            self.grid_mut()[row * cols + col] = Cell::BLANK;
            self.col = 0;
            self.line_feed();
        }
        let (row, col, pen) = (self.row, self.col, self.pen);
        let at = row * cols + col;
        let grid = self.grid_mut();
        // Overwriting one half of a wide character blanks the other half.
        if grid[at].tail && col > 0 {
            grid[at - 1] = Cell::BLANK;
        }
        if col + 1 < cols && grid[at + 1].tail {
            grid[at + 1] = Cell::BLANK;
        }
        grid[at] = Cell {
            ch,
            style: pen,
            tail: false,
        };
        if width == 2 {
            grid[at + 1] = Cell {
                ch: ' ',
                style: pen,
                tail: true,
            };
        }
        self.col += width;
        if self.col >= cols {
            self.col = cols - 1;
            self.pending_wrap = true;
        }
    }

    fn line_feed(&mut self) {
        if self.row == self.bottom {
            self.scroll_up(1);
        } else if self.row + 1 < self.rows {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        if self.row == self.top {
            self.scroll_down(1);
        } else {
            self.row = self.row.saturating_sub(1);
        }
    }

    fn scroll_up(&mut self, count: usize) {
        let (top, bottom, cols) = (self.top, self.bottom, self.cols);
        let count = count.min(bottom - top + 1);
        let grid = self.grid_mut();
        grid.copy_within((top + count) * cols..(bottom + 1) * cols, top * cols);
        grid[(bottom + 1 - count) * cols..(bottom + 1) * cols].fill(Cell::BLANK);
    }

    fn scroll_down(&mut self, count: usize) {
        let (top, bottom, cols) = (self.top, self.bottom, self.cols);
        let count = count.min(bottom - top + 1);
        let grid = self.grid_mut();
        grid.copy_within(
            top * cols..(bottom + 1 - count) * cols,
            (top + count) * cols,
        );
        grid[top * cols..(top + count) * cols].fill(Cell::BLANK);
    }

    fn insert_lines(&mut self, count: usize) {
        if self.row < self.top || self.row > self.bottom {
            return;
        }
        let (saved_top, row) = (self.top, self.row);
        self.top = row;
        self.scroll_down(count);
        self.top = saved_top;
        self.col = 0;
        self.pending_wrap = false;
    }

    fn delete_lines(&mut self, count: usize) {
        if self.row < self.top || self.row > self.bottom {
            return;
        }
        let (saved_top, row) = (self.top, self.row);
        self.top = row;
        self.scroll_up(count);
        self.top = saved_top;
        self.col = 0;
        self.pending_wrap = false;
    }

    fn insert_chars(&mut self, count: usize) {
        let (row, col, cols) = (self.row, self.col, self.cols);
        let count = count.min(cols - col);
        let grid = self.grid_mut();
        let line = &mut grid[row * cols..(row + 1) * cols];
        line.copy_within(col..cols - count, col + count);
        line[col..col + count].fill(Cell::BLANK);
        self.pending_wrap = false;
    }

    fn delete_chars(&mut self, count: usize) {
        let (row, col, cols) = (self.row, self.col, self.cols);
        let count = count.min(cols - col);
        let grid = self.grid_mut();
        let line = &mut grid[row * cols..(row + 1) * cols];
        line.copy_within(col + count..cols, col);
        line[cols - count..].fill(Cell::BLANK);
        self.pending_wrap = false;
    }

    fn erase_chars(&mut self, count: usize) {
        let (row, col, cols) = (self.row, self.col, self.cols);
        let end = (col + count).min(cols);
        self.grid_mut()[row * cols + col..row * cols + end].fill(Cell::BLANK);
    }

    fn erase_line(&mut self, mode: usize) {
        let (row, col, cols) = (self.row, self.col, self.cols);
        let (from, to) = match mode {
            0 => (col, cols),
            1 => (0, col + 1),
            _ => (0, cols),
        };
        self.grid_mut()[row * cols + from..row * cols + to.min(cols)].fill(Cell::BLANK);
    }

    fn erase_display(&mut self, mode: usize) {
        let (row, col, cols, rows) = (self.row, self.col, self.cols, self.rows);
        let at = row * cols + col;
        let grid = self.grid_mut();
        match mode {
            0 => grid[at..rows * cols].fill(Cell::BLANK),
            1 => grid[..(at + 1).min(rows * cols)].fill(Cell::BLANK),
            _ => grid.fill(Cell::BLANK),
        }
    }

    fn set_region(&mut self) {
        let top = self.count(0) - 1;
        let bottom = self.arg(1, self.rows).clamp(1, self.rows) - 1;
        if top < bottom {
            self.top = top;
            self.bottom = bottom;
        } else {
            self.top = 0;
            self.bottom = self.rows - 1;
        }
        self.row = 0;
        self.col = 0;
        self.pending_wrap = false;
    }

    // ─── what a viewer is shown ─────────────────────────────────────────────

    /// The screen as plain text, one line per row, trailing blanks removed.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        for row in 0..self.rows {
            let line: String = self.grid()[row * self.cols..(row + 1) * self.cols]
                .iter()
                .filter(|cell| !cell.tail)
                .map(|cell| cell.ch)
                .collect();
            text.push_str(line.trim_end());
            text.push('\n');
        }
        text
    }

    /// What a viewer shows: the visible grid, as runs of text in one style.
    #[must_use]
    pub fn frame(&self) -> Frame {
        let mut lines = Vec::with_capacity(self.rows);
        for row in 0..self.rows {
            let cells = &self.grid()[row * self.cols..(row + 1) * self.cols];
            let mut runs: Vec<Run> = Vec::new();
            for cell in cells.iter().filter(|cell| !cell.tail) {
                match runs.last_mut() {
                    Some(run) if run.style == cell.style => run.text.push(cell.ch),
                    _ => runs.push(Run {
                        style: cell.style,
                        text: cell.ch.to_string(),
                    }),
                }
            }
            // A blank tail in the default style is what the viewer's erase-to-end gives.
            while let Some(run) = runs.last_mut() {
                if run.style != Style::default() {
                    break;
                }
                let kept = run.text.trim_end_matches(' ').len();
                run.text.truncate(kept);
                if run.text.is_empty() {
                    runs.pop();
                } else {
                    break;
                }
            }
            lines.push(runs);
        }
        Frame {
            rows: self.rows as u16,
            cols: self.cols as u16,
            cursor_row: self.row as u16,
            cursor_col: self.col as u16,
            cursor_visible: self.cursor_visible,
            lines,
        }
    }
}

/// A run of text in one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// How it looks.
    pub style: Style,
    /// What it says: printable characters only.
    pub text: String,
}

/// One picture of a pane: its size, its cursor and its rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Rows of the pane.
    pub rows: u16,
    /// Columns of the pane.
    pub cols: u16,
    /// Cursor row, from zero.
    pub cursor_row: u16,
    /// Cursor column, from zero.
    pub cursor_col: u16,
    /// Whether the child showed its cursor.
    pub cursor_visible: bool,
    /// One list of runs per row.
    pub lines: Vec<Vec<Run>>,
}

/// The most a decoded frame may hold: a hostile peer cannot make a viewer allocate more.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

impl Frame {
    /// The frame as bytes: sizes, cursor, then per row its runs.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        fn color(out: &mut Vec<u8>, color: Color) {
            match color {
                Color::Default => out.push(0),
                Color::Indexed(index) => out.extend([1, index]),
                Color::Rgb(r, g, b) => out.extend([2, r, g, b]),
            }
        }
        let mut out = Vec::new();
        for value in [self.rows, self.cols, self.cursor_row, self.cursor_col] {
            out.extend(value.to_be_bytes());
        }
        out.push(u8::from(self.cursor_visible));
        for line in &self.lines {
            out.extend((line.len() as u16).to_be_bytes());
            for run in line {
                out.push(run.style.flags);
                color(&mut out, run.style.fg);
                color(&mut out, run.style.bg);
                let text = run.text.as_bytes();
                out.extend((text.len() as u16).to_be_bytes());
                out.extend(text);
            }
        }
        out
    }

    /// Read a frame, trusting nothing: every size is bounded, every colour and attribute
    /// is validated, the text must be UTF-8 and loses every control character.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        struct Reader<'a> {
            bytes: &'a [u8],
            at: usize,
        }
        impl<'a> Reader<'a> {
            fn take(&mut self, count: usize) -> Option<&'a [u8]> {
                let end = self.at.checked_add(count)?;
                let slice = self.bytes.get(self.at..end)?;
                self.at = end;
                Some(slice)
            }
            fn u8(&mut self) -> Option<u8> {
                self.take(1).map(|slice| slice[0])
            }
            fn u16(&mut self) -> Option<u16> {
                self.take(2)
                    .map(|slice| u16::from_be_bytes([slice[0], slice[1]]))
            }
            fn color(&mut self) -> Option<Color> {
                match self.u8()? {
                    0 => Some(Color::Default),
                    1 => Some(Color::Indexed(self.u8()?)),
                    2 => Some(Color::Rgb(self.u8()?, self.u8()?, self.u8()?)),
                    _ => None,
                }
            }
        }
        if bytes.len() > MAX_FRAME_BYTES {
            return None;
        }
        let mut reader = Reader { bytes, at: 0 };
        let (rows, cols) = (reader.u16()?, reader.u16()?);
        let (cursor_row, cursor_col) = (reader.u16()?, reader.u16()?);
        let cursor_visible = reader.u8()? != 0;
        if !(2..=MAX_DIMENSION as u16).contains(&rows)
            || !(2..=MAX_DIMENSION as u16).contains(&cols)
            || usize::from(rows) * usize::from(cols) > MAX_CELLS
        {
            return None;
        }
        let mut lines = Vec::with_capacity(usize::from(rows));
        for _ in 0..rows {
            let runs = reader.u16()?;
            if usize::from(runs) > usize::from(cols) {
                return None;
            }
            let mut line = Vec::with_capacity(usize::from(runs));
            for _ in 0..runs {
                let flags = reader.u8()?;
                if flags & !KNOWN_FLAGS != 0 {
                    return None;
                }
                let (fg, bg) = (reader.color()?, reader.color()?);
                let length = usize::from(reader.u16()?);
                let text = std::str::from_utf8(reader.take(length)?).ok()?;
                line.push(Run {
                    style: Style { fg, bg, flags },
                    text: text.chars().filter(|ch| !ch.is_control()).collect(),
                });
            }
            lines.push(line);
        }
        (reader.at == bytes.len()).then_some(Self {
            rows,
            cols,
            cursor_row,
            cursor_col,
            cursor_visible,
            lines,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(rows: usize, cols: usize, output: &str) -> Screen {
        let mut screen = Screen::new(rows, cols);
        screen.feed(output.as_bytes());
        screen
    }

    #[test]
    fn text_wraps_scrolls_and_overwrites_like_a_terminal() {
        let wrapped = screen(3, 4, "abcdef");
        assert_eq!(wrapped.text(), "abcd\nef\n\n");
        let scrolled = screen(2, 4, "one\r\ntwo\r\nthree");
        assert_eq!(scrolled.text(), "thre\ne\n");
        let moved = screen(3, 6, "hello\x1b[1;1HJ\x1b[3;3Hx");
        assert_eq!(moved.text(), "Jello\n\n  x\n");
        let erased = screen(2, 8, "abcdefgh\x1b[1;4H\x1b[K");
        assert_eq!(erased.text(), "abc\n\n");
    }

    #[test]
    fn a_shrink_keeps_a_whole_wide_character_and_blanks_a_cut_one() {
        let mut whole = screen(2, 6, "ab世cd");
        whole.resize(2, 4);
        assert_eq!(whole.text(), "ab世\n\n");
        let mut cut = screen(2, 6, "abc世d");
        cut.resize(2, 4);
        assert_eq!(
            cut.text(),
            "abc\n\n",
            "no half of the wide character is left"
        );
    }

    #[test]
    fn a_screen_is_bounded_by_its_cells_so_its_worst_frame_fits_a_message() {
        let screen = Screen::new(MAX_DIMENSION, MAX_DIMENSION);
        assert!(screen.rows() * screen.cols() <= MAX_CELLS);
        let mut shrunk = Screen::new(30, 130);
        shrunk.resize(MAX_DIMENSION, MAX_DIMENSION);
        assert!(shrunk.rows() * shrunk.cols() <= MAX_CELLS);
        let mut styled = Screen::new(MAX_DIMENSION, MAX_DIMENSION);
        for _ in 0..styled.rows() * styled.cols() {
            styled.feed(b"\x1b[1;38;2;200;201;202;48;2;1;2;3mx\x1b[0;4;31;42my");
        }
        assert!(styled.frame().encode().len() <= MAX_FRAME_BYTES);
    }

    #[test]
    fn colours_attributes_and_the_alternate_screen_are_kept() {
        let mut screen = screen(
            2,
            10,
            "\x1b[1;31mred\x1b[0m \x1b[38;2;1;2;3mrgb\x1b[48;5;200mbg",
        );
        let frame = screen.frame();
        let first = &frame.lines[0];
        assert_eq!(first[0].text, "red");
        assert_eq!(first[0].style.flags, BOLD);
        assert_eq!(first[0].style.fg, Color::Indexed(1));
        assert_eq!(first[2].style.fg, Color::Rgb(1, 2, 3));
        assert_eq!(first[3].style.bg, Color::Indexed(200));
        screen.feed(b"\x1b[?1049h\x1b[HALT");
        assert_eq!(screen.text(), "ALT\n\n");
        screen.feed(b"\x1b[?1049l");
        assert!(screen.text().starts_with("red rgbbg"));
    }

    #[test]
    fn wide_characters_take_two_cells_and_cut_nothing_in_half() {
        let wide = screen(2, 4, "a\u{4e2d}b");
        assert_eq!(wide.text(), "a\u{4e2d}b\n\n");
        let overwritten = screen(1 + 1, 4, "\u{4e2d}\x1b[1;1Hx");
        assert_eq!(overwritten.text(), "x\n\n");
    }

    #[test]
    fn a_frame_round_trips_and_refuses_what_is_not_one() {
        let frame = screen(3, 8, "\x1b[4munder\x1b[0m \x1b[7mrev").frame();
        let bytes = frame.encode();
        assert_eq!(Frame::decode(&bytes), Some(frame.clone()));
        assert_eq!(Frame::decode(&bytes[..bytes.len() - 1]), None);
        let mut extra = bytes.clone();
        extra.push(0);
        assert_eq!(Frame::decode(&extra), None);
        let mut huge = bytes.clone();
        huge[0] = 0xff;
        assert_eq!(Frame::decode(&huge), None);
        // An unknown attribute bit is not a style.
        let mut flags = Screen::new(2, 2);
        flags.feed(b"x");
        let mut forged = flags.frame().encode();
        let at = 4 * 2 + 1 + 2;
        forged[at] = 0x80;
        assert_eq!(Frame::decode(&forged), None);
    }

    #[test]
    fn a_hostile_stream_leaves_only_printable_cells() {
        // Clipboard write, title, device control, application command, mouse and paste
        // modes, status and attribute queries, a bell, a charset switch, and two bare C1
        // bytes, around the one word that is meant to be seen.
        let hostile: &[u8] =
            b"\x1b]52;c;aGFjaw==\x07\x1b]0;title\x1b\\\x1bP1$r0m\x1b\\\x1b_x\x1b\\\
             \x1b[?1000h\x1b[?2004h\x1b[6n\x1b[c\x1b[>0q\x07\x1b(0\x9b\x90visible";
        let mut screen = Screen::new(2, 30);
        screen.feed(hostile);
        let frame = screen.frame();
        for line in &frame.lines {
            for run in line {
                assert!(
                    run.text.chars().all(|ch| !ch.is_control()),
                    "{:?}",
                    run.text
                );
            }
        }
        let text = screen.text();
        assert!(text.contains("visible"), "{text}");
        assert!(
            !text.contains("aGFjaw") && !text.contains("title"),
            "{text}"
        );
    }

    #[test]
    fn an_unterminated_string_is_cancelled_and_a_resize_keeps_what_fits() {
        let mut screen = screen(2, 8, "\x1b]0;never ended");
        screen.feed(b"\x18after");
        assert_eq!(screen.text(), "after\n\n");
        screen.resize(3, 3);
        assert_eq!(screen.text(), "aft\n\n\n");
        assert_eq!((screen.rows(), screen.cols()), (3, 3));
    }
}
