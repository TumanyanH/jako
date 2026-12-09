// SPDX-License-Identifier: GPL-2.0-only
//! The cell grid between the terminal and the compositor (U5).
//!
//! The terminal app keeps a [`Screen`] mirroring what the compositor has,
//! and [`updates`] encodes only the rows of its [`Term`] that differ from
//! it. The compositor keeps its own [`Screen`] and [`Screen::apply`]s
//! them, so it can always redraw the window from its own state (what undo
//! needs).
//!
//! An update is a header and changed rows, all little-endian:
//! - header: `cols u16, rows u16, cursor x u16, cursor y u16` (`0xFFFF`
//!   for a hidden cursor);
//! - each row: `y u16, runs u16`, then each run of cells with the same
//!   look: `fg [4], bg [4], attrs u8, cells u16, bytes u16`, then that
//!   many bytes of UTF-8 (one character per cell).
//!
//! Colours are `[0, 0, 0, 0]` for the default, `[1, n, 0, 0]` for an
//! indexed one and `[2, r, g, b]` for a direct one.

use crate::{Cell, Color, Term};
use alloc::vec;
use alloc::vec::Vec;

/// Size of the header.
pub const HEADER: usize = 8;
/// What a cursor field holds for a hidden cursor.
const HIDDEN: u16 = 0xFFFF;

/// A grid of cells and a cursor: what one side knows of the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// The cursor, if shown.
    pub cursor: Option<(u16, u16)>,
    cells: Vec<Cell>,
}

impl Screen {
    /// A blank screen.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cursor: None,
            cells: vec![Cell::default(); usize::from(cols) * usize::from(rows)],
        }
    }

    /// The cell at (`x`, `y`) (blank outside).
    pub fn cell(&self, x: u16, y: u16) -> Cell {
        if x >= self.cols {
            return Cell::default();
        }
        self.cells
            .get(usize::from(y) * usize::from(self.cols) + usize::from(x))
            .copied()
            .unwrap_or_default()
    }

    fn row(&self, y: u16) -> &[Cell] {
        let c = usize::from(self.cols);
        let y = usize::from(y);
        self.cells.get(y * c..(y + 1) * c).unwrap_or(&[])
    }

    fn row_mut(&mut self, y: u16) -> &mut [Cell] {
        let c = usize::from(self.cols);
        let y = usize::from(y);
        self.cells.get_mut(y * c..(y + 1) * c).unwrap_or(&mut [])
    }

    /// Apply one update. Returns the rows that changed, including the
    /// cursor's old and new rows, or `None` for a malformed update (which
    /// changes nothing). A new size clears the screen first.
    pub fn apply(&mut self, data: &[u8]) -> Option<Vec<u16>> {
        let mut r = Reader { data, at: 0 };
        let (cols, rows) = (r.u16()?, r.u16()?);
        let (cx, cy) = (r.u16()?, r.u16()?);
        if cols == 0 || rows == 0 || cols > 1024 || rows > 1024 {
            return None;
        }
        // Decode everything before changing anything.
        let mut changed: Vec<(u16, Vec<Cell>)> = Vec::new();
        while !r.done() {
            let y = r.u16()?;
            if y >= rows {
                return None;
            }
            let runs = r.u16()?;
            let mut line = Vec::with_capacity(usize::from(cols));
            for _ in 0..runs {
                let fg = r.color()?;
                let bg = r.color()?;
                let attrs = r.u8()?;
                let n = usize::from(r.u16()?);
                let len = usize::from(r.u16()?);
                let text = core::str::from_utf8(r.bytes(len)?).ok()?;
                let mut chars = text.chars();
                for _ in 0..n {
                    let ch = chars.next()?;
                    line.push(Cell { ch, fg, bg, attrs });
                }
                if chars.next().is_some() {
                    return None;
                }
            }
            line.resize(usize::from(cols), Cell::default());
            line.truncate(usize::from(cols));
            changed.push((y, line));
        }
        let mut out = Vec::new();
        if (cols, rows) != (self.cols, self.rows) {
            *self = Screen::new(cols, rows);
            out.extend(0..rows);
        }
        let cursor = (cx != HIDDEN && cx < cols && cy < rows).then_some((cx, cy));
        if cursor != self.cursor {
            out.extend(self.cursor.map(|c| c.1));
            out.extend(cursor.map(|c| c.1));
            self.cursor = cursor;
        }
        for (y, line) in changed {
            self.row_mut(y).copy_from_slice(&line);
            out.push(y);
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn done(&self) -> bool {
        self.at >= self.data.len()
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let b = self.data.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(b)
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1)?.first().copied()
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.bytes(2)?;
        Some(u16::from_le_bytes([*b.first()?, *b.get(1)?]))
    }

    fn color(&mut self) -> Option<Color> {
        match *self.bytes(4)? {
            [0, ..] => Some(Color::Default),
            [1, n, ..] => Some(Color::Indexed(n)),
            [2, r, g, b] => Some(Color::Rgb(r, g, b)),
            _ => None,
        }
    }
}

fn put_color(out: &mut Vec<u8>, c: Color) {
    out.extend_from_slice(&match c {
        Color::Default => [0, 0, 0, 0],
        Color::Indexed(n) => [1, n, 0, 0],
        Color::Rgb(r, g, b) => [2, r, g, b],
    });
}

fn put_row(out: &mut Vec<u8>, y: u16, cells: &[Cell]) {
    out.extend_from_slice(&y.to_le_bytes());
    let runs_at = out.len();
    out.extend_from_slice(&[0, 0]);
    let mut runs: u16 = 0;
    let mut i = 0;
    while let Some(first) = cells.get(i) {
        let mut j = i;
        let mut text = alloc::string::String::new();
        while let Some(c) = cells.get(j)
            && (c.fg, c.bg, c.attrs) == (first.fg, first.bg, first.attrs)
        {
            text.push(c.ch);
            j += 1;
        }
        put_color(out, first.fg);
        put_color(out, first.bg);
        out.push(first.attrs);
        out.extend_from_slice(&((j - i) as u16).to_le_bytes());
        out.extend_from_slice(&(text.len() as u16).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        runs += 1;
        i = j;
    }
    if let Some(slot) = out.get_mut(runs_at..runs_at + 2) {
        slot.copy_from_slice(&runs.to_le_bytes());
    }
}

/// The updates that bring `sent` to `term`'s screen, each at most `max`
/// bytes (a row is never split, so one row may exceed it), and `sent`
/// brought up to date. Empty when nothing changed.
pub fn updates(term: &Term, sent: &mut Screen, max: usize) -> Vec<Vec<u8>> {
    let (cols, rows) = (term.cols(), term.rows());
    let resized = (cols, rows) != (sent.cols, sent.rows);
    if resized {
        *sent = Screen::new(cols, rows);
    }
    let cursor = term.cursor();
    let header = |out: &mut Vec<u8>| {
        out.extend_from_slice(&cols.to_le_bytes());
        out.extend_from_slice(&rows.to_le_bytes());
        let (cx, cy) = cursor.unwrap_or((HIDDEN, HIDDEN));
        out.extend_from_slice(&cx.to_le_bytes());
        out.extend_from_slice(&cy.to_le_bytes());
    };
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut cur = Vec::new();
    header(&mut cur);
    for y in 0..rows {
        let line: Vec<Cell> = (0..cols).map(|x| term.cell(x, y)).collect();
        if !resized && sent.row(y) == line.as_slice() {
            continue;
        }
        let mut row = Vec::new();
        put_row(&mut row, y, &line);
        if cur.len() > HEADER && cur.len() + row.len() > max {
            out.push(core::mem::take(&mut cur));
            header(&mut cur);
        }
        cur.extend_from_slice(&row);
        sent.row_mut(y).copy_from_slice(&line);
    }
    if cur.len() > HEADER || resized || cursor != sent.cursor {
        out.push(cur);
    }
    sent.cursor = cursor;
    out
}
