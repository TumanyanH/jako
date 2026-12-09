// SPDX-License-Identifier: MIT OR Apache-2.0
//! The Jako toolkit (U3, ADR-0044): retained widget trees.
//!
//! An app describes its window as a tree of [`Node`]s and sends it (in its
//! wire form, [`encode`]) to the compositor whenever it changes. The
//! compositor lays the tree out ([`layout`]), draws it with the theme's
//! tokens ([`render`]), and reports clicks on buttons and fields back to
//! the app as [`click_code`]s. All of a window's state is then in the
//! compositor's memory, which is what whole-system undo needs: nothing
//! about a window lives in shared memory or in the kernel.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use jako_theme::draw::{Canvas, Font, Rect};
use jako_theme::{Color, Size, Theme};

/// A widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// Children top to bottom.
    Column(Vec<Node>),
    /// Children left to right.
    Row(Vec<Node>),
    /// A line (or lines) of text in the UI font.
    Text(String),
    /// Text in the monospaced font on a grid, showing its last lines that
    /// fit (a log, a shell). Takes the space left in a column.
    Mono(String),
    /// A button: a click reports its `id`.
    Button {
        /// What a click reports.
        id: u16,
        /// Its label.
        label: String,
    },
    /// A one-line text field (the app edits the text; a click reports `id`).
    Input {
        /// What a click reports.
        id: u16,
        /// Its text.
        text: String,
        /// Drawn with the focus outline.
        focused: bool,
    },
    /// Empty space that takes what is left in a column or row.
    Spacer,
}

/// Largest id a click can report.
pub const MAX_ID: u16 = 0x0FFF;
/// Click codes are `CLICK | id` on the app's key pipe.
pub const CLICK: u16 = 0xE000;
/// Deepest tree [`decode`] accepts.
pub const MAX_DEPTH: usize = 16;
/// Most nodes [`decode`] accepts.
pub const MAX_NODES: usize = 512;

/// The key code a click on widget `id` is reported as.
pub fn click_code(id: u16) -> u16 {
    CLICK | (id & MAX_ID)
}

/// The widget id of a click code, if it is one.
pub fn clicked(code: u16) -> Option<u16> {
    (code & !MAX_ID == CLICK).then_some(code & MAX_ID)
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let n = b.len().min(u16::MAX as usize);
    out.extend_from_slice(&(n as u16).to_le_bytes());
    out.extend_from_slice(b.get(..n).unwrap_or(&[]));
}

fn encode_into(n: &Node, out: &mut Vec<u8>) {
    match n {
        Node::Column(c) | Node::Row(c) => {
            out.push(if matches!(n, Node::Column(_)) { 1 } else { 2 });
            out.extend_from_slice(&(c.len() as u16).to_le_bytes());
            for child in c {
                encode_into(child, out);
            }
        }
        Node::Text(t) => {
            out.push(3);
            put_str(out, t);
        }
        Node::Mono(t) => {
            out.push(4);
            put_str(out, t);
        }
        Node::Button { id, label } => {
            out.push(5);
            out.extend_from_slice(&id.to_le_bytes());
            put_str(out, label);
        }
        Node::Input { id, text, focused } => {
            out.push(6);
            out.extend_from_slice(&id.to_le_bytes());
            out.push(u8::from(*focused));
            put_str(out, text);
        }
        Node::Spacer => out.push(7),
    }
}

/// The wire form of a tree.
pub fn encode(n: &Node) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(n, &mut out);
    out
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
    nodes: usize,
}

impl Reader<'_> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        let v = u16::from_le_bytes(self.b.get(self.at..self.at + 2)?.try_into().ok()?);
        self.at += 2;
        Some(v)
    }
    fn str(&mut self) -> Option<String> {
        let n = usize::from(self.u16()?);
        let s = core::str::from_utf8(self.b.get(self.at..self.at + n)?).ok()?;
        self.at += n;
        Some(String::from(s))
    }
    fn node(&mut self, depth: usize) -> Option<Node> {
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return None;
        }
        Some(match self.u8()? {
            k @ (1 | 2) => {
                let n = usize::from(self.u16()?);
                let mut c = Vec::new();
                for _ in 0..n {
                    c.push(self.node(depth + 1)?);
                }
                if k == 1 {
                    Node::Column(c)
                } else {
                    Node::Row(c)
                }
            }
            3 => Node::Text(self.str()?),
            4 => Node::Mono(self.str()?),
            5 => Node::Button {
                id: self.u16()? & MAX_ID,
                label: self.str()?,
            },
            6 => Node::Input {
                id: self.u16()? & MAX_ID,
                focused: self.u8()? != 0,
                text: self.str()?,
            },
            7 => Node::Spacer,
            _ => return None,
        })
    }
}

/// Parse a tree's wire form (bounded in depth and size; `None` if
/// malformed or followed by anything).
pub fn decode(b: &[u8]) -> Option<Node> {
    let mut r = Reader { b, at: 0, nodes: 0 };
    let n = r.node(0)?;
    (r.at == b.len()).then_some(n)
}

/// The fonts and theme a tree is laid out and drawn with.
#[derive(Debug, Clone, Copy)]
pub struct Style<'a> {
    /// Tokens.
    pub theme: &'a Theme,
    /// The UI font.
    pub ui: &'a Font,
    /// The monospaced font.
    pub mono: &'a Font,
}

impl Style<'_> {
    fn gap(&self) -> u32 {
        self.theme.px(Size::Inset)
    }
    fn control_h(&self) -> u32 {
        self.ui.line_height() + 2 * self.gap()
    }
}

/// A widget placed by [`layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// Where it is.
    pub rect: Rect,
    /// Its id, if clicks on it are reported.
    pub id: Option<u16>,
}

/// The natural size of `n` (`flex` nodes take what is left).
fn measure(n: &Node, s: &Style<'_>) -> (u32, u32, bool) {
    let g = s.gap();
    match n {
        Node::Text(t) => {
            let lines = t.split('\n').count().max(1) as u32;
            let w = t.split('\n').map(|l| s.ui.width(l)).max().unwrap_or(0);
            (w, lines * s.ui.line_height(), false)
        }
        Node::Mono(_) | Node::Spacer => (0, 0, true),
        Node::Button { label, .. } => (s.ui.width(label) + 4 * g, s.control_h(), false),
        Node::Input { .. } => (16 * s.ui.cell(), s.control_h(), false),
        Node::Column(c) => {
            let mut w = 0;
            let mut h = 0;
            let mut flex = false;
            for (i, child) in c.iter().enumerate() {
                let (cw, ch, f) = measure(child, s);
                w = w.max(cw);
                h += ch + if i > 0 { g } else { 0 };
                flex |= f;
            }
            (w, h, flex)
        }
        Node::Row(c) => {
            let mut w = 0;
            let mut h = 0;
            for (i, child) in c.iter().enumerate() {
                let (cw, ch, _) = measure(child, s);
                w += cw + if i > 0 { g } else { 0 };
                h = h.max(ch);
            }
            (w, h, false)
        }
    }
}

fn place(n: &Node, r: Rect, s: &Style<'_>, out: &mut Vec<(Rect, Node)>) {
    let g = s.gap();
    match n {
        Node::Column(c) | Node::Row(c) => {
            let vertical = matches!(n, Node::Column(_));
            let sizes: Vec<(u32, u32, bool)> = c.iter().map(|x| measure(x, s)).collect();
            // In a column, anything flexible (a spacer, a log, a column
            // holding one) shares the height left; in a row, spacers do.
            let flex = |child: &Node, sz: &(u32, u32, bool)| {
                if vertical {
                    sz.2
                } else {
                    matches!(child, Node::Spacer)
                }
            };
            let main = |sz: &(u32, u32, bool)| if vertical { sz.1 } else { sz.0 };
            let total_gap = g * c.len().saturating_sub(1) as u32;
            let fixed: u32 = c
                .iter()
                .zip(&sizes)
                .filter(|(x, z)| !flex(x, z))
                .map(|(_, z)| main(z))
                .sum();
            let flex_n = c.iter().zip(&sizes).filter(|(x, z)| flex(x, z)).count() as u32;
            let room = if vertical { r.h } else { r.w };
            let spare = room.saturating_sub(fixed + total_gap);
            let mut at = if vertical { r.y } else { r.x };
            for (child, sz) in c.iter().zip(&sizes) {
                let len = if flex(child, sz) {
                    spare / flex_n.max(1)
                } else {
                    main(sz)
                };
                let cr = if vertical {
                    Rect::new(r.x, at, r.w, len.min((r.y + r.h).saturating_sub(at)))
                } else {
                    Rect::new(at, r.y, len.min((r.x + r.w).saturating_sub(at)), r.h)
                };
                place(child, cr, s, out);
                at += len + g;
            }
        }
        _ => out.push((r, n.clone())),
    }
}

/// Lay `n` out in `area`: the leaf widgets with their rectangles.
pub fn layout(n: &Node, area: Rect, s: &Style<'_>) -> Vec<Placed> {
    leaves(n, area, s)
        .into_iter()
        .map(|(rect, node)| Placed {
            rect,
            id: match node {
                Node::Button { id, .. } | Node::Input { id, .. } => Some(id),
                _ => None,
            },
        })
        .collect()
}

fn leaves(n: &Node, area: Rect, s: &Style<'_>) -> Vec<(Rect, Node)> {
    let mut out = Vec::new();
    place(n, area, s, &mut out);
    out
}

/// The id of the clickable widget at (`x`, `y`), if any.
pub fn hit(n: &Node, area: Rect, s: &Style<'_>, x: u32, y: u32) -> Option<u16> {
    layout(n, area, s)
        .into_iter()
        .find(|p| {
            x >= p.rect.x && y >= p.rect.y && x < p.rect.x + p.rect.w && y < p.rect.y + p.rect.h
        })
        .and_then(|p| p.id)
}

/// Draw `n` into `area` of `cv`, over the window's surface color.
pub fn render(n: &Node, area: Rect, s: &Style<'_>, cv: &mut Canvas<'_>) {
    let t = s.theme;
    cv.fill(area, t.color(Color::Surface));
    let g = s.gap();
    for (r, node) in leaves(n, area, s) {
        match node {
            Node::Text(text) => {
                for (i, line) in text.split('\n').enumerate() {
                    let y = r.y + i as u32 * s.ui.line_height();
                    s.ui.draw(cv, r.x, y, line, t.color(Color::Text), r);
                }
            }
            Node::Mono(text) => {
                let lh = s.mono.line_height().max(1);
                let cols = (r.w / s.mono.cell()).max(1) as usize;
                let mut lines: Vec<String> = Vec::new();
                for line in text.split('\n') {
                    let chars: Vec<char> = line.chars().collect();
                    if chars.is_empty() {
                        lines.push(String::new());
                    }
                    for chunk in chars.chunks(cols) {
                        lines.push(chunk.iter().collect());
                    }
                }
                let fit = (r.h / lh) as usize;
                let skip = lines.len().saturating_sub(fit);
                for (i, line) in lines.iter().skip(skip).enumerate() {
                    s.mono
                        .draw_grid(cv, r.x, r.y + i as u32 * lh, line, t.color(Color::Text), r);
                }
            }
            Node::Button { label, .. } => {
                cv.fill(r, t.color(Color::Button));
                let w = s.ui.width(&label);
                let x = r.x + r.w.saturating_sub(w) / 2;
                let y = r.y + r.h.saturating_sub(s.ui.line_height()) / 2;
                s.ui.draw(cv, x, y, &label, t.color(Color::ButtonText), r);
            }
            Node::Input { text, focused, .. } => {
                let edge = if focused {
                    t.color(Color::FieldFocus)
                } else {
                    t.color(Color::Border)
                };
                cv.fill(r, edge);
                let inner = r.inset(if focused { 2 } else { 1 });
                cv.fill(inner, t.color(Color::Field));
                let y = r.y + r.h.saturating_sub(s.ui.line_height()) / 2;
                s.ui.draw(cv, inner.x + g, y, &text, t.color(Color::Text), inner);
            }
            Node::Column(_) | Node::Row(_) | Node::Spacer => {}
        }
    }
}

#[cfg(test)]
mod tests;
