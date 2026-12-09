// SPDX-License-Identifier: GPL-2.0-only
//! The terminal emulator's portable core (U5).
//!
//! [`Term`] takes the bytes a program writes to the master end of a pty and
//! keeps the screen they describe: a grid of [`Cell`]s, the cursor, and
//! the modes programs switch. The sequences are those of xterm, as
//! `TERM=xterm-256color` promises: cursor movement, erasing, insert and
//! delete, scroll regions, the alternate screen, 16, 256 and direct
//! colours, the DEC line-drawing set, and the reports programs ask for
//! (cursor position, device attributes), which [`Term::take_replies`]
//! hands back to be written to the master.
//!
//! [`Term::key`] turns a key press into the bytes a program expects for
//! it, following the modes the program set (application cursor keys).
//!
//! The terminal holds no history of what scrolled off (not yet), and every
//! character takes one cell: double-width characters are drawn in one.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
mod tests;
pub mod wire;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// A colour of a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    /// The theme's foreground or background.
    #[default]
    Default,
    /// One of the 256 xterm colours (0–15 the theme's palette).
    Indexed(u8),
    /// A direct colour.
    Rgb(u8, u8, u8),
}

/// Cell attributes ([`Cell::attrs`]).
pub mod attr {
    /// Bold.
    pub const BOLD: u8 = 1;
    /// Faint.
    pub const DIM: u8 = 2;
    /// Italic.
    pub const ITALIC: u8 = 4;
    /// Underlined.
    pub const UNDERLINE: u8 = 8;
    /// Foreground and background swapped.
    pub const REVERSE: u8 = 16;
    /// Not shown.
    pub const HIDDEN: u8 = 32;
    /// Crossed out.
    pub const STRIKE: u8 = 64;
}

/// One character cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// The character (a space when empty).
    pub ch: char,
    /// Foreground.
    pub fg: Color,
    /// Background.
    pub bg: Color,
    /// [`attr`] bits.
    pub attrs: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::Default,
            bg: Color::Default,
            attrs: 0,
        }
    }
}

/// The attributes new characters get.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Pen {
    fg: Color,
    bg: Color,
    attrs: u8,
}

impl Pen {
    /// What erasing leaves: a space in the current background (xterm's
    /// "background colour erase").
    fn blank(&self) -> Cell {
        Cell {
            bg: self.bg,
            ..Cell::default()
        }
    }
}

/// A screen's cells, row after row.
#[derive(Debug, Clone)]
struct Grid {
    cols: usize,
    rows: usize,
    cells: Vec<Cell>,
}

impl Grid {
    fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); cols * rows],
        }
    }

    fn row(&mut self, y: usize) -> &mut [Cell] {
        let (c, r) = (self.cols, self.rows);
        if y >= r {
            return &mut [];
        }
        self.cells.get_mut(y * c..(y + 1) * c).unwrap_or(&mut [])
    }

    fn fill(&mut self, y: usize, from: usize, to: usize, blank: Cell) {
        let row = self.row(y);
        let to = to.min(row.len());
        if let Some(part) = row.get_mut(from.min(to)..to) {
            part.fill(blank);
        }
    }

    /// Move rows `top..=bottom` up by `n`, blanking the bottom ones.
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize, blank: Cell) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let n = n.min(bottom - top + 1);
        let c = self.cols;
        if let Some(s) = self.cells.get_mut(top * c..(bottom + 1) * c) {
            s.rotate_left(n * c);
        }
        for y in bottom + 1 - n..=bottom {
            self.fill(y, 0, c, blank);
        }
    }

    /// Move rows `top..=bottom` down by `n`, blanking the top ones.
    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize, blank: Cell) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let n = n.min(bottom - top + 1);
        let c = self.cols;
        if let Some(s) = self.cells.get_mut(top * c..(bottom + 1) * c) {
            s.rotate_right(n * c);
        }
        for y in top..top + n {
            self.fill(y, 0, c, blank);
        }
    }

    /// The same screen at a new size: rows and columns are cut or added
    /// at the bottom and right.
    fn resized(&self, cols: usize, rows: usize) -> Self {
        let mut g = Self::new(cols, rows);
        for y in 0..rows.min(self.rows) {
            for x in 0..cols.min(self.cols) {
                if let (Some(d), Some(s)) = (
                    g.cells.get_mut(y * cols + x),
                    self.cells.get(y * self.cols + x),
                ) {
                    *d = *s;
                }
            }
        }
        g
    }
}

/// What DECSC saves and DECRC restores.
#[derive(Debug, Clone, Copy)]
struct Saved {
    x: usize,
    y: usize,
    pen: Pen,
    origin: bool,
    g0_lines: bool,
}

/// Where the parser is in an escape sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    /// After `ESC` and an intermediate byte (`(`, `)`, `#`, ...).
    EscInter(u8),
    Csi,
    Osc,
    /// `ESC` inside an OSC string: `\` ends it.
    OscEsc,
    /// A DCS, SOS, PM or APC string, ignored up to its end.
    Str,
    StrEsc,
}

/// The pointer-reporting modes a program can turn on (recorded, not yet
/// reported).
pub mod mouse {
    /// Off.
    pub const OFF: u16 = 0;
}

/// A key the terminal can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A character key.
    Char(char),
    /// Enter.
    Enter,
    /// Backspace.
    Backspace,
    /// Tab.
    Tab,
    /// Shift+Tab.
    BackTab,
    /// Escape.
    Escape,
    /// Cursor up.
    Up,
    /// Cursor down.
    Down,
    /// Cursor right.
    Right,
    /// Cursor left.
    Left,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Insert.
    Insert,
    /// Delete.
    Delete,
    /// F1 to F12.
    F(u8),
}

/// Modifier keys held with a [`Key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    /// Shift.
    pub shift: bool,
    /// Alt.
    pub alt: bool,
    /// Control.
    pub ctrl: bool,
}

impl Mods {
    /// xterm's modifier parameter: 1 + shift + 2 alt + 4 ctrl.
    fn param(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }
}

/// The longest OSC string kept (a window title).
const MAX_OSC: usize = 512;
/// The most parameters of one control sequence.
const MAX_PARAMS: usize = 32;

/// A terminal: the screen and the state of the parser.
#[derive(Debug, Clone)]
pub struct Term {
    grid: Grid,
    /// The screen not shown: the main one while the alternate one is up.
    other: Grid,
    alt: bool,
    x: usize,
    y: usize,
    /// The last column was written: the next character wraps first.
    wrap_next: bool,
    pen: Pen,
    top: usize,
    bottom: usize,
    origin: bool,
    autowrap: bool,
    insert: bool,
    newline_mode: bool,
    app_cursor: bool,
    app_keypad: bool,
    cursor_visible: bool,
    bracketed_paste: bool,
    mouse: u16,
    saved: Option<Saved>,
    alt_saved: Option<Saved>,
    tabs: Vec<bool>,
    /// G0 is the DEC line-drawing set.
    g0_lines: bool,
    /// G1 is the DEC line-drawing set.
    g1_lines: bool,
    /// Shifted out to G1.
    shift_out: bool,
    title: String,
    replies: Vec<u8>,
    state: State,
    /// Parameters of the sequence being read: the value, and whether a
    /// colon (a sub-parameter) came before it.
    params: Vec<(u32, bool)>,
    param: Option<u32>,
    colon: bool,
    private: u8,
    inter: u8,
    osc: Vec<u8>,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    last: char,
    bell: bool,
}

impl Term {
    /// A blank terminal of `cols` × `rows` (each at least 1).
    pub fn new(cols: u16, rows: u16) -> Self {
        let (c, r) = (usize::from(cols.max(1)), usize::from(rows.max(1)));
        Self {
            grid: Grid::new(c, r),
            other: Grid::new(c, r),
            alt: false,
            x: 0,
            y: 0,
            wrap_next: false,
            pen: Pen::default(),
            top: 0,
            bottom: r - 1,
            origin: false,
            autowrap: true,
            insert: false,
            newline_mode: false,
            app_cursor: false,
            app_keypad: false,
            cursor_visible: true,
            bracketed_paste: false,
            mouse: mouse::OFF,
            saved: None,
            alt_saved: None,
            tabs: default_tabs(c),
            g0_lines: false,
            g1_lines: false,
            shift_out: false,
            title: String::new(),
            replies: Vec::new(),
            state: State::Ground,
            params: Vec::new(),
            param: None,
            colon: false,
            private: 0,
            inter: 0,
            osc: Vec::new(),
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            last: ' ',
            bell: false,
        }
    }

    /// Columns.
    pub fn cols(&self) -> u16 {
        self.grid.cols as u16
    }

    /// Rows.
    pub fn rows(&self) -> u16 {
        self.grid.rows as u16
    }

    /// The cell at column `x`, row `y` (a blank one outside the screen).
    pub fn cell(&self, x: u16, y: u16) -> Cell {
        let (x, y) = (usize::from(x), usize::from(y));
        if x >= self.grid.cols {
            return Cell::default();
        }
        self.grid
            .cells
            .get(y * self.grid.cols + x)
            .copied()
            .unwrap_or_default()
    }

    /// Row `y` as text, without trailing spaces.
    pub fn line(&self, y: u16) -> String {
        let s: String = (0..self.cols()).map(|x| self.cell(x, y).ch).collect();
        String::from(s.trim_end())
    }

    /// The whole screen as text, one line per row.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for y in 0..self.rows() {
            s.push_str(&self.line(y));
            s.push('\n');
        }
        s
    }

    /// The cursor's column and row, or `None` while a program hides it.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor_visible
            .then_some((self.x as u16, self.y as u16))
    }

    /// The window title a program set (OSC 0 or 2).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Whether the alternate screen is up (full-screen programs use it).
    pub fn alternate(&self) -> bool {
        self.alt
    }

    /// Whether the program wants pasted text bracketed.
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// The pointer-reporting mode the program asked for (1000–1003, or
    /// [`mouse::OFF`]).
    pub fn mouse_mode(&self) -> u16 {
        self.mouse
    }

    /// Whether the bell rang since the last call.
    pub fn take_bell(&mut self) -> bool {
        core::mem::take(&mut self.bell)
    }

    /// Replies to the program's queries, to be written to the master.
    pub fn take_replies(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.replies)
    }

    /// Change the size. The scroll region becomes the whole screen; the
    /// caller tells the program (`TIOCSWINSZ`).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (c, r) = (usize::from(cols.max(1)), usize::from(rows.max(1)));
        if (c, r) == (self.grid.cols, self.grid.rows) {
            return;
        }
        // Keep the cursor's row on screen when the screen gets shorter:
        // drop rows from the top, as xterm does.
        if self.y >= r {
            let n = self.y + 1 - r;
            let blank = Cell::default();
            let b = self.grid.rows - 1;
            self.grid.scroll_up(0, b, n, blank);
            self.y = r - 1;
        }
        self.grid = self.grid.resized(c, r);
        self.other = self.other.resized(c, r);
        self.x = self.x.min(c - 1);
        self.top = 0;
        self.bottom = r - 1;
        self.wrap_next = false;
        self.tabs = default_tabs(c);
    }

    /// Feed bytes the program wrote.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    /// The bytes key `key` with `mods` sends to the program.
    pub fn key(&self, key: Key, mods: Mods) -> Vec<u8> {
        let mut out = Vec::new();
        let csi_mod = |out: &mut Vec<u8>, num: &str, end: u8| {
            out.extend_from_slice(b"\x1b[");
            out.extend_from_slice(num.as_bytes());
            if mods != Mods::default() {
                if num.is_empty() {
                    out.push(b'1');
                }
                out.push(b';');
                push_num(out, u32::from(mods.param()));
            }
            out.push(end);
        };
        let ss3_or_csi = |out: &mut Vec<u8>, end: u8, app: bool| {
            if mods == Mods::default() {
                out.extend_from_slice(if app { b"\x1bO" } else { b"\x1b[" });
                out.push(end);
            } else {
                csi_mod(out, "", end);
            }
        };
        match key {
            Key::Char(c) => {
                if mods.alt {
                    out.push(0x1b);
                }
                if mods.ctrl {
                    let b = match c {
                        'a'..='z' => Some(c as u8 - b'a' + 1),
                        'A'..='Z' => Some(c as u8 - b'A' + 1),
                        '@' | ' ' | '2' => Some(0),
                        '[' | '3' => Some(0x1b),
                        '\\' | '4' => Some(0x1c),
                        ']' | '5' => Some(0x1d),
                        '^' | '6' => Some(0x1e),
                        '_' | '-' | '7' => Some(0x1f),
                        '?' | '8' => Some(0x7f),
                        _ => None,
                    };
                    if let Some(b) = b {
                        out.push(b);
                        return out;
                    }
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Key::Enter => {
                if mods.alt {
                    out.push(0x1b);
                }
                out.extend_from_slice(if self.newline_mode { b"\r\n" } else { b"\r" });
            }
            Key::Backspace => {
                if mods.alt {
                    out.push(0x1b);
                }
                out.push(if mods.ctrl { 0x08 } else { 0x7f });
            }
            Key::Tab => out.push(b'\t'),
            Key::BackTab => out.extend_from_slice(b"\x1b[Z"),
            Key::Escape => out.push(0x1b),
            Key::Up => ss3_or_csi(&mut out, b'A', self.app_cursor),
            Key::Down => ss3_or_csi(&mut out, b'B', self.app_cursor),
            Key::Right => ss3_or_csi(&mut out, b'C', self.app_cursor),
            Key::Left => ss3_or_csi(&mut out, b'D', self.app_cursor),
            Key::Home => ss3_or_csi(&mut out, b'H', self.app_cursor),
            Key::End => ss3_or_csi(&mut out, b'F', self.app_cursor),
            Key::Insert => csi_mod(&mut out, "2", b'~'),
            Key::Delete => csi_mod(&mut out, "3", b'~'),
            Key::PageUp => csi_mod(&mut out, "5", b'~'),
            Key::PageDown => csi_mod(&mut out, "6", b'~'),
            Key::F(n @ 1..=4) => ss3_or_csi(&mut out, b'P' + n - 1, true),
            Key::F(n) => {
                let code = match n {
                    5 => "15",
                    6 => "17",
                    7 => "18",
                    8 => "19",
                    9 => "20",
                    10 => "21",
                    11 => "23",
                    12 => "24",
                    _ => return out,
                };
                csi_mod(&mut out, code, b'~');
            }
        }
        out
    }

    /// Text pasted into the terminal, bracketed if the program asked.
    pub fn paste(&self, text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[200~");
        }
        // The program must not see a fake end of the paste.
        out.extend(text.replace("\x1b[201~", "").replace('\n', "\r").bytes());
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[201~");
        }
        out
    }

    fn byte(&mut self, b: u8) {
        // CAN and SUB cancel any sequence; ESC starts a new one, except
        // inside strings, where it may be the start of ST.
        match (self.state, b) {
            (_, 0x18 | 0x1a) => {
                self.state = State::Ground;
                return;
            }
            (State::Osc, 0x1b) => {
                self.state = State::OscEsc;
                return;
            }
            (State::Str, 0x1b) => {
                self.state = State::StrEsc;
                return;
            }
            (State::Ground | State::Esc | State::EscInter(_) | State::Csi, 0x1b) => {
                self.utf8_need = 0;
                self.state = State::Esc;
                return;
            }
            _ => {}
        }
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::EscInter(i) => {
                if b < 0x20 {
                    self.control(b);
                } else if (0x20..0x30).contains(&b) {
                    self.state = State::EscInter(b);
                } else {
                    self.state = State::Ground;
                    self.esc_inter(i, b);
                }
            }
            State::Csi => self.csi_byte(b),
            State::Osc => match b {
                0x07 => {
                    self.osc_end();
                    self.state = State::Ground;
                }
                _ => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(b);
                    }
                }
            },
            State::OscEsc => {
                if b == b'\\' {
                    self.osc_end();
                }
                self.state = State::Ground;
                if b != b'\\' {
                    self.byte(0x1b);
                    self.byte(b);
                }
            }
            State::Str => {}
            State::StrEsc => {
                self.state = if b == b'\\' {
                    State::Ground
                } else {
                    State::Str
                };
            }
        }
    }

    fn ground(&mut self, b: u8) {
        if self.utf8_need > 0 && b & 0xC0 != 0x80 {
            // A sequence cut short.
            self.utf8_need = 0;
            self.print('\u{FFFD}');
        }
        if b < 0x20 || b == 0x7f {
            self.control(b);
            return;
        }
        if b < 0x80 {
            self.print(char::from(b));
            return;
        }
        // UTF-8.
        if self.utf8_need > 0 && b & 0xC0 == 0x80 {
            if let Some(s) = self.utf8.get_mut(self.utf8_len) {
                *s = b;
            }
            self.utf8_len += 1;
            if self.utf8_len == self.utf8_need {
                self.utf8_need = 0;
                let c = core::str::from_utf8(self.utf8.get(..self.utf8_len).unwrap_or(&[]))
                    .ok()
                    .and_then(|s| s.chars().next())
                    .unwrap_or('\u{FFFD}');
                self.print(c);
            }
            return;
        }
        let need = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => {
                self.print('\u{FFFD}');
                return;
            }
        };
        self.utf8 = [b, 0, 0, 0];
        self.utf8_len = 1;
        self.utf8_need = need;
    }

    fn control(&mut self, b: u8) {
        match b {
            0x07 => self.bell = true,
            0x08 => {
                self.x = self.x.saturating_sub(1);
                self.wrap_next = false;
            }
            0x09 => self.tab(1),
            0x0a..=0x0c => {
                self.linefeed();
                if self.newline_mode {
                    self.x = 0;
                }
            }
            0x0d => {
                self.x = 0;
                self.wrap_next = false;
            }
            0x0e => self.shift_out = true,
            0x0f => self.shift_out = false,
            _ => {}
        }
    }

    fn esc(&mut self, b: u8) {
        self.state = State::Ground;
        match b {
            b'[' => {
                self.params.clear();
                self.param = None;
                self.colon = false;
                self.private = 0;
                self.inter = 0;
                self.state = State::Csi;
            }
            b']' => {
                self.osc.clear();
                self.state = State::Osc;
            }
            b'P' | b'X' | b'^' | b'_' => self.state = State::Str,
            0x20..=0x2f => self.state = State::EscInter(b),
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.linefeed(),
            b'E' => {
                self.linefeed();
                self.x = 0;
            }
            b'M' => self.reverse_index(),
            b'H' => {
                if let Some(t) = self.tabs.get_mut(self.x) {
                    *t = true;
                }
            }
            b'=' => self.app_keypad = true,
            b'>' => self.app_keypad = false,
            b'c' => self.reset(),
            b'\\' => {}
            b if b < 0x20 => self.control(b),
            _ => {}
        }
    }

    fn esc_inter(&mut self, inter: u8, b: u8) {
        match (inter, b) {
            (b'(', b'0') => self.g0_lines = true,
            (b'(', _) => self.g0_lines = false,
            (b')', b'0') => self.g1_lines = true,
            (b')', _) => self.g1_lines = false,
            // DECALN: fill the screen with E.
            (b'#', b'8') => {
                let e = Cell {
                    ch: 'E',
                    ..Cell::default()
                };
                self.grid.cells.fill(e);
                self.x = 0;
                self.y = 0;
            }
            _ => {}
        }
    }

    fn csi_byte(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                let d = u32::from(b - b'0');
                self.param = Some(
                    self.param
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(d)
                        .min(65535),
                );
            }
            b';' | b':' => {
                if self.params.len() < MAX_PARAMS {
                    self.params.push((self.param.unwrap_or(0), self.colon));
                }
                self.param = None;
                self.colon = b == b':';
            }
            b'<'..=b'?' => self.private = b,
            0x20..=0x2f => self.inter = b,
            0x40..=0x7e => {
                if (self.param.is_some() || !self.params.is_empty())
                    && self.params.len() < MAX_PARAMS
                {
                    self.params.push((self.param.unwrap_or(0), self.colon));
                }
                self.state = State::Ground;
                self.csi(b);
            }
            b if b < 0x20 => self.control(b),
            _ => self.state = State::Ground,
        }
    }

    /// Parameter `i` (sub-parameters not counted), or `default` when it
    /// is missing or 0.
    fn arg(&self, i: usize, default: u32) -> u32 {
        match self.params.iter().filter(|p| !p.1).nth(i) {
            Some(&(v, _)) if v != 0 => v,
            _ => default,
        }
    }

    fn n(&self, i: usize) -> usize {
        self.arg(i, 1) as usize
    }

    fn csi(&mut self, end: u8) {
        let (cols, rows) = (self.grid.cols, self.grid.rows);
        match (self.private, self.inter, end) {
            (0, 0, b'@') => {
                let blank = self.pen.blank();
                let (x, n) = (self.x, self.n(0));
                let row = self.grid.row(self.y);
                if let Some(part) = row.get_mut(x..) {
                    let n = n.min(part.len());
                    part.rotate_right(n);
                    if let Some(p) = part.get_mut(..n) {
                        p.fill(blank);
                    }
                }
                self.wrap_next = false;
            }
            (0, 0, b'A') => self.move_rows(-(self.n(0) as isize)),
            (0, 0, b'B' | b'e') => self.move_rows(self.n(0) as isize),
            (0, 0, b'C' | b'a') => self.goto_x(self.x + self.n(0)),
            (0, 0, b'D') => self.goto_x(self.x.saturating_sub(self.n(0))),
            (0, 0, b'E') => {
                self.move_rows(self.n(0) as isize);
                self.x = 0;
            }
            (0, 0, b'F') => {
                self.move_rows(-(self.n(0) as isize));
                self.x = 0;
            }
            (0, 0, b'G' | b'`') => self.goto_x(self.n(0) - 1),
            (0, 0, b'H' | b'f') => {
                let (r, c) = (self.n(0) - 1, self.n(1) - 1);
                self.goto(c, r);
            }
            (0, 0, b'I') => self.tab(self.n(0)),
            (0, 0, b'Z') => {
                for _ in 0..self.n(0) {
                    self.x = self.x.saturating_sub(1);
                    while self.x > 0 && !self.tabs.get(self.x).copied().unwrap_or(false) {
                        self.x -= 1;
                    }
                }
                self.wrap_next = false;
            }
            (0 | b'?', 0, b'J') => self.erase_display(self.arg(0, 0)),
            (0 | b'?', 0, b'K') => self.erase_line(self.arg(0, 0)),
            (0, 0, b'L') => {
                if (self.top..=self.bottom).contains(&self.y) {
                    let blank = self.pen.blank();
                    self.grid.scroll_down(self.y, self.bottom, self.n(0), blank);
                    self.x = 0;
                    self.wrap_next = false;
                }
            }
            (0, 0, b'M') => {
                if (self.top..=self.bottom).contains(&self.y) {
                    let blank = self.pen.blank();
                    self.grid.scroll_up(self.y, self.bottom, self.n(0), blank);
                    self.x = 0;
                    self.wrap_next = false;
                }
            }
            (0, 0, b'P') => {
                let blank = self.pen.blank();
                let (x, n) = (self.x, self.n(0));
                let row = self.grid.row(self.y);
                if let Some(part) = row.get_mut(x..) {
                    let n = n.min(part.len());
                    part.rotate_left(n);
                    let len = part.len();
                    if let Some(p) = part.get_mut(len - n..) {
                        p.fill(blank);
                    }
                }
                self.wrap_next = false;
            }
            (0, 0, b'S') => {
                let blank = self.pen.blank();
                self.grid.scroll_up(self.top, self.bottom, self.n(0), blank);
            }
            (0, 0, b'T') => {
                let blank = self.pen.blank();
                self.grid
                    .scroll_down(self.top, self.bottom, self.n(0), blank);
            }
            (0, 0, b'X') => {
                let blank = self.pen.blank();
                let x = self.x;
                self.grid.fill(self.y, x, x + self.n(0), blank);
                self.wrap_next = false;
            }
            (0, 0, b'b') => {
                let c = self.last;
                for _ in 0..self.n(0).min(cols * rows) {
                    self.print(c);
                }
            }
            (0, 0, b'c') => {
                if self.arg(0, 0) == 0 {
                    // A VT220 with colour, as xterm answers.
                    self.replies.extend_from_slice(b"\x1b[?62;22c");
                }
            }
            (b'>', 0, b'c') => self.replies.extend_from_slice(b"\x1b[>1;10;0c"),
            (0, 0, b'd') => {
                let r = self.n(0) - 1;
                let x = self.x;
                self.goto(x, r);
            }
            (0, 0, b'g') => match self.arg(0, 0) {
                0 => {
                    if let Some(t) = self.tabs.get_mut(self.x) {
                        *t = false;
                    }
                }
                3 => self.tabs.fill(false),
                _ => {}
            },
            (0, 0, b'h') => self.set_ansi_modes(true),
            (0, 0, b'l') => self.set_ansi_modes(false),
            (b'?', 0, b'h') => self.set_dec_modes(true),
            (b'?', 0, b'l') => self.set_dec_modes(false),
            (0, 0, b'm') => self.sgr(),
            (0, 0, b'n') => match self.arg(0, 0) {
                5 => self.replies.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let y = if self.origin {
                        self.y.saturating_sub(self.top)
                    } else {
                        self.y
                    };
                    self.replies.extend_from_slice(b"\x1b[");
                    push_num(&mut self.replies, y as u32 + 1);
                    self.replies.push(b';');
                    push_num(&mut self.replies, self.x as u32 + 1);
                    self.replies.push(b'R');
                }
                _ => {}
            },
            (0, 0, b'r') => {
                let top = self.arg(0, 1) as usize - 1;
                let bottom = (self.arg(1, rows as u32) as usize).min(rows) - 1;
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.goto(0, 0);
                }
            }
            (0, 0, b's') => self.save_cursor(),
            (0, 0, b'u') => self.restore_cursor(),
            (0, 0, b't') => {
                // Report the size in characters.
                if self.arg(0, 0) == 18 {
                    self.replies.extend_from_slice(b"\x1b[8;");
                    push_num(&mut self.replies, rows as u32);
                    self.replies.push(b';');
                    push_num(&mut self.replies, cols as u32);
                    self.replies.push(b't');
                }
            }
            (0, b'!', b'p') => self.soft_reset(),
            _ => {}
        }
    }

    fn set_ansi_modes(&mut self, on: bool) {
        for i in 0..self.params.len() {
            match self.params.get(i).map(|p| p.0) {
                Some(4) => self.insert = on,
                Some(20) => self.newline_mode = on,
                _ => {}
            }
        }
    }

    fn set_dec_modes(&mut self, on: bool) {
        let modes: Vec<u32> = self.params.iter().map(|p| p.0).collect();
        for m in modes {
            match m {
                1 => self.app_cursor = on,
                6 => {
                    self.origin = on;
                    self.goto(0, 0);
                }
                7 => self.autowrap = on,
                25 => self.cursor_visible = on,
                47 | 1047 => self.switch_screen(on, false),
                1048 => {
                    if on {
                        self.save_cursor();
                    } else {
                        self.restore_cursor();
                    }
                }
                1049 => self.switch_screen(on, true),
                1000..=1003 => self.mouse = if on { m as u16 } else { mouse::OFF },
                2004 => self.bracketed_paste = on,
                _ => {}
            }
        }
    }

    /// Switch to the alternate screen (`on`) or back to the main one.
    /// With `cursor` (mode 1049), the cursor is saved on the way in and
    /// restored on the way out.
    fn switch_screen(&mut self, on: bool, cursor: bool) {
        if on == self.alt {
            return;
        }
        if on && cursor {
            self.alt_saved = Some(self.saved_now());
        }
        core::mem::swap(&mut self.grid, &mut self.other);
        self.alt = on;
        if on {
            let blank = self.pen.blank();
            self.grid.cells.fill(blank);
        }
        if !on
            && cursor
            && let Some(s) = self.alt_saved.take()
        {
            self.restore(s);
        }
        self.wrap_next = false;
    }

    fn sgr(&mut self) {
        if self.params.is_empty() {
            self.pen = Pen::default();
            return;
        }
        let p: Vec<(u32, bool)> = self.params.clone();
        let mut i = 0;
        while let Some(&(v, _)) = p.get(i) {
            i += 1;
            // Sub-parameters of this one.
            let mut subs: Vec<u32> = Vec::new();
            while let Some(&(s, true)) = p.get(i) {
                subs.push(s);
                i += 1;
            }
            match v {
                0 => self.pen = Pen::default(),
                1 => self.pen.attrs |= attr::BOLD,
                2 => self.pen.attrs |= attr::DIM,
                3 => self.pen.attrs |= attr::ITALIC,
                4 => {
                    if subs.first() == Some(&0) {
                        self.pen.attrs &= !attr::UNDERLINE;
                    } else {
                        self.pen.attrs |= attr::UNDERLINE;
                    }
                }
                7 => self.pen.attrs |= attr::REVERSE,
                8 => self.pen.attrs |= attr::HIDDEN,
                9 => self.pen.attrs |= attr::STRIKE,
                21 => self.pen.attrs |= attr::UNDERLINE,
                22 => self.pen.attrs &= !(attr::BOLD | attr::DIM),
                23 => self.pen.attrs &= !attr::ITALIC,
                24 => self.pen.attrs &= !attr::UNDERLINE,
                27 => self.pen.attrs &= !attr::REVERSE,
                28 => self.pen.attrs &= !attr::HIDDEN,
                29 => self.pen.attrs &= !attr::STRIKE,
                30..=37 => self.pen.fg = Color::Indexed((v - 30) as u8),
                39 => self.pen.fg = Color::Default,
                40..=47 => self.pen.bg = Color::Indexed((v - 40) as u8),
                49 => self.pen.bg = Color::Default,
                90..=97 => self.pen.fg = Color::Indexed((v - 90 + 8) as u8),
                100..=107 => self.pen.bg = Color::Indexed((v - 100 + 8) as u8),
                38 | 48 | 58 => {
                    // Colon form: 38:5:n or 38:2:[cs]:r:g:b. Semicolon form:
                    // the following parameters.
                    let args: Vec<u32> = if subs.is_empty() {
                        let mode = p.get(i).map(|q| q.0);
                        let take = match mode {
                            Some(5) => 2,
                            Some(2) => 4,
                            _ => 1,
                        };
                        let a = p.iter().skip(i).take(take).map(|q| q.0).collect();
                        i += take;
                        a
                    } else if subs.first() == Some(&2) && subs.len() >= 5 {
                        // Skip the colour space id.
                        let mut a = vec![2];
                        a.extend(subs.iter().skip(subs.len() - 3));
                        a
                    } else {
                        subs
                    };
                    let color = match args.as_slice() {
                        [5, n, ..] => Some(Color::Indexed((*n).min(255) as u8)),
                        [2, r, g, b, ..] => Some(Color::Rgb(
                            (*r).min(255) as u8,
                            (*g).min(255) as u8,
                            (*b).min(255) as u8,
                        )),
                        _ => None,
                    };
                    match (v, color) {
                        (38, Some(c)) => self.pen.fg = c,
                        (48, Some(c)) => self.pen.bg = c,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn osc_end(&mut self) {
        let s = String::from_utf8_lossy(&self.osc).into_owned();
        if let Some((code, text)) = s.split_once(';')
            && (code == "0" || code == "2")
        {
            self.title = String::from(text);
        }
        self.osc.clear();
    }

    fn print(&mut self, c: char) {
        let lines = if self.shift_out {
            self.g1_lines
        } else {
            self.g0_lines
        };
        let c = if lines { line_drawing(c) } else { c };
        if self.wrap_next {
            if self.autowrap {
                self.x = 0;
                self.linefeed();
            }
            self.wrap_next = false;
        }
        let cell = Cell {
            ch: c,
            fg: self.pen.fg,
            bg: self.pen.bg,
            attrs: self.pen.attrs,
        };
        let (x, insert) = (self.x, self.insert);
        let row = self.grid.row(self.y);
        if insert && let Some(part) = row.get_mut(x..) {
            part.rotate_right(1);
        }
        if let Some(slot) = row.get_mut(x) {
            *slot = cell;
        }
        if self.x + 1 >= self.grid.cols {
            self.wrap_next = true;
        } else {
            self.x += 1;
        }
        self.last = c;
    }

    fn linefeed(&mut self) {
        if self.y == self.bottom {
            let blank = self.pen.blank();
            self.grid.scroll_up(self.top, self.bottom, 1, blank);
        } else if self.y + 1 < self.grid.rows {
            self.y += 1;
        }
        self.wrap_next = false;
    }

    fn reverse_index(&mut self) {
        if self.y == self.top {
            let blank = self.pen.blank();
            self.grid.scroll_down(self.top, self.bottom, 1, blank);
        } else if self.y > 0 {
            self.y -= 1;
        }
        self.wrap_next = false;
    }

    fn tab(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.x + 1;
            while x < self.grid.cols && !self.tabs.get(x).copied().unwrap_or(false) {
                x += 1;
            }
            self.x = x.min(self.grid.cols - 1);
        }
        self.wrap_next = false;
    }

    /// Move to column `x`, row `y` (relative to the scroll region in
    /// origin mode), clamped.
    fn goto(&mut self, x: usize, y: usize) {
        let (lo, hi) = if self.origin {
            (self.top, self.bottom)
        } else {
            (0, self.grid.rows - 1)
        };
        self.x = x.min(self.grid.cols - 1);
        self.y = (lo + y).min(hi);
        self.wrap_next = false;
    }

    fn goto_x(&mut self, x: usize) {
        self.x = x.min(self.grid.cols - 1);
        self.wrap_next = false;
    }

    /// Move `n` rows, stopping at the scroll region's edge if the cursor
    /// is inside it, else at the screen's.
    fn move_rows(&mut self, n: isize) {
        let (lo, hi) = if (self.top..=self.bottom).contains(&self.y) {
            (self.top, self.bottom)
        } else {
            (0, self.grid.rows - 1)
        };
        let y = (self.y as isize + n).clamp(lo as isize, hi as isize);
        self.y = y as usize;
        self.wrap_next = false;
    }

    fn erase_display(&mut self, how: u32) {
        let blank = self.pen.blank();
        let (cols, rows) = (self.grid.cols, self.grid.rows);
        match how {
            0 => {
                self.grid.fill(self.y, self.x, cols, blank);
                for y in self.y + 1..rows {
                    self.grid.fill(y, 0, cols, blank);
                }
            }
            1 => {
                for y in 0..self.y {
                    self.grid.fill(y, 0, cols, blank);
                }
                self.grid.fill(self.y, 0, self.x + 1, blank);
            }
            2 => self.grid.cells.fill(blank),
            _ => {}
        }
        self.wrap_next = false;
    }

    fn erase_line(&mut self, how: u32) {
        let blank = self.pen.blank();
        let cols = self.grid.cols;
        match how {
            0 => self.grid.fill(self.y, self.x, cols, blank),
            1 => self.grid.fill(self.y, 0, self.x + 1, blank),
            2 => self.grid.fill(self.y, 0, cols, blank),
            _ => {}
        }
        self.wrap_next = false;
    }

    fn saved_now(&self) -> Saved {
        Saved {
            x: self.x,
            y: self.y,
            pen: self.pen,
            origin: self.origin,
            g0_lines: self.g0_lines,
        }
    }

    fn restore(&mut self, s: Saved) {
        self.x = s.x.min(self.grid.cols - 1);
        self.y = s.y.min(self.grid.rows - 1);
        self.pen = s.pen;
        self.origin = s.origin;
        self.g0_lines = s.g0_lines;
        self.wrap_next = false;
    }

    fn save_cursor(&mut self) {
        self.saved = Some(self.saved_now());
    }

    fn restore_cursor(&mut self) {
        match self.saved {
            Some(s) => self.restore(s),
            None => {
                self.x = 0;
                self.y = 0;
                self.pen = Pen::default();
                self.wrap_next = false;
            }
        }
    }

    /// DECSTR: modes back to their defaults, the screen kept.
    fn soft_reset(&mut self) {
        self.pen = Pen::default();
        self.top = 0;
        self.bottom = self.grid.rows - 1;
        self.origin = false;
        self.autowrap = true;
        self.insert = false;
        self.app_cursor = false;
        self.app_keypad = false;
        self.cursor_visible = true;
        self.g0_lines = false;
        self.g1_lines = false;
        self.shift_out = false;
        self.saved = None;
    }

    /// RIS: everything back to how a new terminal starts.
    fn reset(&mut self) {
        let mut t = Self::new(self.cols(), self.rows());
        t.replies = core::mem::take(&mut self.replies);
        *self = t;
    }
}

fn default_tabs(cols: usize) -> Vec<bool> {
    (0..cols).map(|x| x % 8 == 0 && x > 0).collect()
}

fn push_num(out: &mut Vec<u8>, n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    let mut n = n;
    loop {
        i -= 1;
        if let Some(d) = buf.get_mut(i) {
            *d = b'0' + (n % 10) as u8;
        }
        n /= 10;
        if n == 0 || i == 0 {
            break;
        }
    }
    out.extend_from_slice(buf.get(i..).unwrap_or(&[]));
}

/// The DEC special graphics character for `c`.
fn line_drawing(c: char) -> char {
    match c {
        '`' => '◆',
        'a' => '▒',
        'f' => '°',
        'g' => '±',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        c => c,
    }
}
