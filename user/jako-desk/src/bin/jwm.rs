// SPDX-License-Identifier: GPL-2.0-only
//! `jwm`: the M8c compositor.
//!
//! It owns the display handle. Windows sit side by side under a status bar.
//! Each window shows the text its client last sent. Tab moves the focus;
//! other keys go to the focused window's client.
//!
//! All of its state (windows, texts, focus) is in its own memory, so undo
//! restores it with everything else. The screen is a device and is not
//! restored: on `REDRAW` (sent after every restore) the compositor draws
//! the whole screen again from its state.
//!
//! # Theme (U1)
//! Every color, size and font comes from the theme named by the second
//! argument (`jwm jako-light`), else [`jako_theme::DEFAULT_THEME`], read
//! from `/os/share/themes/<name>/theme.toml`. Code names only tokens and
//! slots; a missing theme, token or slot falls back to its default (the
//! bitmap font for fonts, a gradient of the desktop colors for the
//! wallpaper), so the desktop always renders.
//!
//! # Drawing
//! Every window, and the bar, has its own pixel buffer, and a text update
//! redraws only the rows that changed. That keeps the memory a step writes
//! (and so what an undo step costs, M8) to a few pages, instead of every
//! page a full-screen frame spans.
//!
//! The status bar shows the clock and the undo status. Both change with
//! time alone, so the bar is declared volatile: screen comparisons skip it.
//! After every batch of events, `mark(1, frame)` tells the kernel the
//! frame is on screen.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;
use jako_abi::{ClockId, Errno, Handle, display, handles, keys};
use jako_desk::{Msg, Record, key_pipe, parse, send};
use jako_rt::{println, sys};
use jako_theme::draw::{Canvas, Font, Rect};
use jako_theme::image::Image;
use jako_theme::{Color, Size, THEME_FILE, THEMES_PATH, Theme};
use jako_vt::wire::Screen;

jako_rt::entry!(main);

/// The theme as the compositor uses it.
#[derive(Debug)]
struct Style {
    theme: Theme,
    ui: Font,
    mono: Font,
    /// `wallpaper/default`, scaled to the desktop area, if the theme has one.
    wallpaper: Option<Image>,
    /// `cursor/default`, if the theme has one.
    cursor: Option<Image>,
}

impl Style {
    /// Load theme `name` for a `w` x `h` screen.
    fn load(name: &str, w: u32, h: u32) -> Style {
        let dir = alloc::format!("{THEMES_PATH}/{name}");
        let theme = match jako_desk::read_file(&alloc::format!("{dir}/{THEME_FILE}")) {
            Ok(bytes) => {
                let (t, warnings) = Theme::parse(core::str::from_utf8(&bytes).unwrap_or(""));
                for w in &warnings {
                    println!("jwm: {name}/theme.toml:{}: {}", w.line, w.what);
                }
                t
            }
            Err(e) => {
                println!("jwm: theme `{name}`: {e:?}; using the defaults");
                Theme::default()
            }
        };
        let slot = |s: &str| {
            theme
                .slot(s)
                .and_then(|p| jako_desk::read_file(&alloc::format!("{dir}/{p}")).ok())
        };
        let ui = Font::load(slot("font/ui").as_deref(), theme.px(Size::FontUi));
        let mono = Font::load(slot("font/mono").as_deref(), theme.px(Size::FontMono));
        let desk_h = h.saturating_sub(theme.px(Size::Bar)).max(1);
        let wallpaper = slot("wallpaper/default")
            .and_then(|b| Image::parse(&b))
            .map(|i| i.cover(w, desk_h));
        let cursor = slot("cursor/default").and_then(|b| Image::parse(&b));
        Style {
            theme,
            ui,
            mono,
            wallpaper,
            cursor,
        }
    }

    fn c(&self, c: Color) -> u32 {
        self.theme.color(c)
    }

    fn px(&self, s: Size) -> u32 {
        self.theme.px(s)
    }
}

/// A pixel buffer: a window's or the bar's.
#[derive(Debug, Default)]
struct Surface {
    w: u32,
    h: u32,
    px: Vec<u32>,
}

impl Surface {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            px: vec![0; (w * h) as usize],
        }
    }

    fn canvas(&mut self) -> Canvas<'_> {
        Canvas::new(&mut self.px, self.w, self.h)
    }

    fn fill(&mut self, r: Rect, color: u32) {
        self.canvas().fill(r, color);
    }

    /// Put the part `r` of this surface on screen, with the surface's
    /// top-left corner at (`sx`, `sy`).
    fn present(&self, disp: Handle, r: Rect, sx: u32, sy: u32) {
        if r.w == 0 || r.h == 0 {
            return;
        }
        let at = (r.y * self.w + r.x) as usize;
        let rect = display::rect((sx + r.x) as u16, (sy + r.y) as u16, r.w as u16, r.h as u16);
        if let Err(e) = sys::display_present(disp, self.px.get(at..).unwrap_or(&[]), self.w, rect) {
            println!("jwm: present: {e:?}");
        }
    }
}

#[derive(Debug)]
struct Win {
    id: u8,
    title: String,
    text: String,
    keys: Option<Handle>,
    surf: Surface,
    /// Where the surface is on screen.
    at: Rect,
    /// The text rows on screen now.
    rows: Vec<String>,
    /// The widget tree, for a toolkit window (U3).
    ui: Option<jako_ui::Node>,
    /// The cell grid, for a terminal window (U5).
    grid: Option<Screen>,
    /// The size in cells last told to a terminal window's client.
    told: (u16, u16),
    /// Moved or resized by the user: no longer tiled.
    placed: bool,
    /// Its workspace (1..=4).
    ws: u8,
}

/// What a drag does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Move,
    Resize,
}

/// A drag in progress (U3).
#[derive(Debug, Clone, Copy)]
struct Drag {
    win: u8,
    mode: DragMode,
    from: (i32, i32),
    orig: Rect,
}

/// The close box's size and the resize grip's.
const GRIP: u32 = 14;

impl Win {
    fn body(&self, st: &Style) -> Rect {
        let b = st.px(Size::Border);
        let t = st.px(Size::Title);
        Rect {
            x: b,
            y: b + t,
            w: self.at.w.saturating_sub(2 * b),
            h: self.at.h.saturating_sub(2 * b + t),
        }
    }

    fn title_bar(&self, st: &Style) -> Rect {
        let b = st.px(Size::Border);
        Rect {
            x: b,
            y: b,
            w: self.at.w.saturating_sub(2 * b),
            h: st.px(Size::Title),
        }
    }

    /// The text wrapped to the window and cut to the rows that fit (the
    /// last ones).
    fn visible(&self, st: &Style) -> Vec<String> {
        let body = self.body(st);
        let inset = st.px(Size::Inset);
        let cols = (body.w.saturating_sub(2 * inset) / st.mono.cell()).max(1) as usize;
        let rows = (body.h.saturating_sub(2 * inset) / st.mono.line_height()) as usize;
        let mut lines: Vec<String> = Vec::new();
        for line in self.text.split('\n') {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                lines.push(String::new());
            }
            for chunk in chars.chunks(cols) {
                lines.push(chunk.iter().collect());
            }
        }
        let skip = lines.len().saturating_sub(rows);
        lines.split_off(skip)
    }

    /// The close box at the right of the title bar, in window coordinates.
    fn close_box(&self, st: &Style) -> Rect {
        let t = self.title_bar(st);
        let side = t.h.saturating_sub(6);
        Rect::new((t.x + t.w).saturating_sub(side + 3), t.y + 3, side, side)
    }

    /// The resize grip in the bottom right corner, in window coordinates.
    fn grip(&self) -> Rect {
        Rect::new(
            self.at.w.saturating_sub(GRIP),
            self.at.h.saturating_sub(GRIP),
            GRIP.min(self.at.w),
            GRIP.min(self.at.h),
        )
    }

    fn jstyle<'a>(st: &'a Style) -> jako_ui::Style<'a> {
        jako_ui::Style {
            theme: &st.theme,
            ui: &st.ui,
            mono: &st.mono,
        }
    }

    /// The widget area: the body less its inset.
    fn ui_area(&self, st: &Style) -> Rect {
        self.body(st).inset(st.px(Size::Inset))
    }

    /// Paint the body of a toolkit window.
    fn paint_ui(&mut self, st: &Style) {
        let body = self.body(st);
        let area = self.ui_area(st);
        let Some(tree) = self.ui.clone() else { return };
        let mut cv = self.surf.canvas();
        cv.fill(body, st.c(Color::Surface));
        jako_ui::render(&tree, area, &Self::jstyle(st), &mut cv);
        self.paint_grip(st);
    }

    fn paint_grip(&mut self, st: &Style) {
        let g = self.grip();
        let c = st.c(Color::Border);
        let mut cv = self.surf.canvas();
        for i in 0..g.w {
            // Two diagonal strokes.
            for d in [3u32, 7] {
                if i + d < g.w {
                    cv.fill(
                        Rect::new(g.x + i, g.y + g.h - 1 - (i + d).min(g.h - 1), 1, 1),
                        c,
                    );
                }
            }
        }
    }

    fn row_rect(&self, st: &Style, row: usize) -> Rect {
        let body = self.body(st);
        let lh = st.mono.line_height();
        Rect {
            x: body.x,
            y: body.y + st.px(Size::Inset) + row as u32 * lh,
            w: body.w,
            h: lh,
        }
    }

    /// Fill the title bar and draw the title, centred vertically.
    fn paint_title(&mut self, st: &Style, focused: bool) {
        let r = self.title_bar(st);
        let (bg, fg) = if focused {
            (st.c(Color::Accent), st.c(Color::AccentText))
        } else {
            (st.c(Color::Title), st.c(Color::TitleText))
        };
        self.surf.fill(r, bg);
        let y = r.y + r.h.saturating_sub(st.ui.line_height()) / 2;
        let x = r.x + st.px(Size::Inset);
        let title = self.title.clone();
        let cb = self.close_box(st);
        let text_clip = Rect {
            w: cb.x.saturating_sub(r.x),
            ..r
        };
        st.ui
            .draw(&mut self.surf.canvas(), x, y, &title, fg, text_clip);
        // The close box: an x in the title's text color.
        let mut cv = self.surf.canvas();
        for i in 2..cb.w.saturating_sub(2) {
            for (dx, dy) in [(i, i), (i, cb.w - 1 - i)] {
                cv.fill(Rect::new(cb.x + dx, cb.y + dy, 2, 1), fg);
            }
        }
    }

    fn draw_title(&mut self, st: &Style, focused: bool, disp: Handle) {
        self.paint_title(st, focused);
        let r = self.title_bar(st);
        self.surf.present(disp, r, self.at.x, self.at.y);
    }

    fn paint_row(&mut self, st: &Style, i: usize, line: &str) {
        let r = self.row_rect(st, i);
        let clip = self.body(st);
        self.surf.fill(r, st.c(Color::Surface));
        let x = r.x + st.px(Size::Inset);
        st.mono.draw_grid(
            &mut self.surf.canvas(),
            x,
            r.y,
            line,
            st.c(Color::Text),
            clip,
        );
    }

    /// Redraw the text rows that differ from what is on screen.
    fn draw_rows(&mut self, st: &Style, disp: Handle) {
        if self.ui.is_some() {
            self.paint_ui(st);
            let body = self.body(st);
            self.surf.present(disp, body, self.at.x, self.at.y);
            return;
        }
        let new = self.visible(st);
        for i in 0..new.len().max(self.rows.len()) {
            let line = new.get(i).cloned().unwrap_or_default();
            if self.rows.get(i).is_some_and(|old| *old == line) {
                continue;
            }
            self.paint_row(st, i, &line);
            let r = self.row_rect(st, i);
            self.surf.present(disp, r, self.at.x, self.at.y);
        }
        self.rows = new;
    }

    /// The size in cells a terminal window has room for.
    fn cells(&self, st: &Style) -> (u16, u16) {
        let a = self.ui_area(st);
        let cols = (a.w / st.mono.cell().max(1)).clamp(1, 1024);
        let rows = (a.h / st.mono.line_height().max(1)).clamp(1, 1024);
        (cols as u16, rows as u16)
    }

    /// Tell a terminal window's client its size in cells, if it changed.
    fn tell_size(&mut self, st: &Style) {
        if self.grid.is_none() {
            return;
        }
        let size = self.cells(st);
        if size == self.told {
            return;
        }
        self.told = size;
        if let Some(k) = self.keys {
            let mut msg = [0u8; 6];
            for (slot, code) in msg.chunks_mut(2).zip([keys::RESIZE, size.0, size.1]) {
                slot.copy_from_slice(&code.to_le_bytes());
            }
            let _ = send(k, &msg);
        }
    }

    /// The rectangle of grid row `y`, in window coordinates.
    fn grid_row_rect(&self, st: &Style, y: u16) -> Rect {
        let a = self.ui_area(st);
        let lh = st.mono.line_height();
        Rect::new(a.x, a.y + u32::from(y) * lh, a.w, lh)
    }

    /// Paint row `y` of the cell grid.
    fn paint_grid_row(&mut self, st: &Style, y: u16) {
        let Some(g) = self.grid.as_ref() else { return };
        let area = self.ui_area(st);
        let r = self.grid_row_rect(st, y);
        if r.y + r.h > area.y + area.h {
            return;
        }
        let cw = st.mono.cell();
        let mut cv = self.surf.canvas();
        cv.fill(r, st.c(Color::Surface));
        let cursor = g.cursor.filter(|c| c.1 == y).map(|c| c.0);
        let mut x = 0u16;
        while x < g.cols {
            let first = g.cell(x, y);
            let at_cursor = cursor == Some(x);
            let (fg, bg) = cell_colors(st, &first, at_cursor);
            let mut text = String::new();
            let mut n = 0u16;
            // A run of cells that look the same; the cursor is its own run.
            while x + n < g.cols {
                let c = g.cell(x + n, y);
                let same = (c.fg, c.bg, c.attrs) == (first.fg, first.bg, first.attrs)
                    && (cursor == Some(x + n)) == at_cursor;
                if !same {
                    break;
                }
                text.push(c.ch);
                n += 1;
            }
            let px = area.x + u32::from(x) * cw;
            if px >= area.x + area.w {
                break;
            }
            let run = Rect::new(px, r.y, u32::from(n) * cw, r.h);
            if bg != st.c(Color::Surface) {
                cv.fill(run, bg);
            }
            st.mono.draw_grid(&mut cv, px, r.y, &text, fg, area);
            if first.attrs & jako_vt::attr::UNDERLINE != 0 {
                cv.fill(Rect::new(px, r.y + r.h.saturating_sub(2), run.w, 1), fg);
            }
            if first.attrs & jako_vt::attr::STRIKE != 0 {
                cv.fill(Rect::new(px, r.y + r.h / 2, run.w, 1), fg);
            }
            x += n.max(1);
        }
    }

    /// Paint and present grid rows `rows` (U5).
    fn draw_grid_rows(&mut self, st: &Style, rows: &[u16], disp: Handle) {
        for &y in rows {
            self.paint_grid_row(st, y);
        }
        if let (Some(&first), Some(&last)) = (rows.first(), rows.last()) {
            let a = self.grid_row_rect(st, first);
            let b = self.grid_row_rect(st, last);
            let r = Rect::new(a.x, a.y, a.w, (b.y + b.h).saturating_sub(a.y));
            let body = self.body(st);
            let r = Rect::new(
                r.x,
                r.y,
                r.w,
                r.h.min((body.y + body.h).saturating_sub(r.y)),
            );
            self.surf.present(disp, r, self.at.x, self.at.y);
        }
    }

    /// Draw everything into a fresh surface and put it on screen.
    fn draw_full(&mut self, st: &Style, focused: bool, disp: Handle) {
        self.paint_full(st, focused);
        let all = Rect::new(0, 0, self.at.w, self.at.h);
        self.surf.present(disp, all, self.at.x, self.at.y);
    }

    /// Paint the whole window into its surface, at its current size,
    /// without presenting it.
    fn paint_full(&mut self, st: &Style, focused: bool) {
        if (self.surf.w, self.surf.h) != (self.at.w, self.at.h) {
            self.surf = Surface::new(self.at.w, self.at.h);
        }
        let all = Rect::new(0, 0, self.at.w, self.at.h);
        self.surf.fill(all, st.c(Color::Border));
        let body = self.body(st);
        self.surf.fill(body, st.c(Color::Surface));
        self.paint_title(st, focused);
        if let Some(rows) = self.grid.as_ref().map(|g| g.rows) {
            for y in 0..rows {
                self.paint_grid_row(st, y);
            }
            self.paint_grip(st);
            self.tell_size(st);
        } else if self.ui.is_some() {
            self.paint_ui(st);
        } else {
            let new = self.visible(st);
            for (i, line) in new.iter().enumerate() {
                self.paint_row(st, i, line);
            }
            self.rows = new;
            self.paint_grip(st);
        }
    }
}

#[derive(Debug)]
struct Wm {
    disp: Handle,
    w: u32,
    h: u32,
    style: Style,
    bar: Surface,
    /// The desktop behind the windows: the wallpaper, a gradient, or one
    /// row of a solid color (`bg_stride` 0, presented as a fill).
    background: Vec<u32>,
    bg_stride: u32,
    /// Sorted by id.
    wins: Vec<Win>,
    focus: Option<u8>,
    /// The user moved the focus; until then it stays on the lowest window,
    /// whichever client connected first.
    focus_moved: bool,
    /// Something was presented since the last mark.
    dirty: bool,
    frames: u64,
    /// The pointer (U2): position and buttons held. Part of the
    /// compositor's state, so undo restores it.
    px: i32,
    py: i32,
    buttons: u8,
    /// The cursor sprite (`cursor/default`, or a generated arrow).
    cursor: Image,
    /// Window ids, bottom to top (U3).
    z: Vec<u8>,
    /// The workspace shown (1..=4).
    ws: u8,
    /// A drag in progress.
    drag: Option<Drag>,
    /// The set of windows changed: tile the ones not placed by hand.
    retile: bool,
    /// The theme in use, and whether the bar shows the clock (the desktop
    /// settings, U4).
    theme: String,
    clock: bool,
}

/// The desktop settings file: the configuration layer's, else the OS
/// image's default (U4).
fn desktop_settings() -> Option<String> {
    let file = jako_settings::DESKTOP_FILE;
    jako_desk::read_file(&alloc::format!("/cfg/system/etc/{file}"))
        .or_else(|_| jako_desk::read_file(&alloc::format!("/os/defaults/etc/{file}")))
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `(theme, clock shown)` from the desktop settings.
fn settings() -> (String, bool) {
    let text = desktop_settings();
    let get = |key| {
        jako_settings::setting(key)
            .map(|s| String::from(jako_settings::value(text.as_deref(), s)))
            .unwrap_or_default()
    };
    let theme = get("theme");
    let theme = if jako_theme::theme_name_ok(&theme) {
        theme
    } else {
        String::from(jako_theme::DEFAULT_THEME)
    };
    (theme, get("clock") != "hidden")
}

/// The 16 base colours of a terminal (Tango), then the xterm cube and
/// greys for 16..=255 (U5).
const TERM_BASE: [u32; 16] = [
    0x000000, 0xCC0000, 0x4E9A06, 0xC4A000, 0x3465A4, 0x75507B, 0x06989A, 0xD3D7CF, 0x555753,
    0xEF2929, 0x8AE234, 0xFCE94F, 0x729FCF, 0xAD7FA8, 0x34E2E2, 0xEEEEEC,
];

fn xterm_color(n: u8) -> u32 {
    match n {
        0..=15 => TERM_BASE.get(usize::from(n)).copied().unwrap_or(0),
        16..=231 => {
            let i = u32::from(n - 16);
            let level = |v: u32| if v == 0 { 0 } else { 55 + 40 * v };
            (level(i / 36) << 16) | (level(i / 6 % 6) << 8) | level(i % 6)
        }
        _ => {
            let g = 8 + 10 * u32::from(n - 232);
            (g << 16) | (g << 8) | g
        }
    }
}

/// A cell's foreground and background on screen: the theme's text and
/// surface for the defaults, attributes applied, and the block cursor
/// drawn reversed.
fn cell_colors(st: &Style, c: &jako_vt::Cell, cursor: bool) -> (u32, u32) {
    use jako_vt::{Color as T, attr};
    let bold = c.attrs & attr::BOLD != 0;
    let mut fg = match c.fg {
        T::Default => st.c(Color::Text),
        T::Indexed(n) => xterm_color(if bold && n < 8 { n + 8 } else { n }),
        T::Rgb(r, g, b) => u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
    };
    let mut bg = match c.bg {
        T::Default => st.c(Color::Surface),
        T::Indexed(n) => xterm_color(n),
        T::Rgb(r, g, b) => u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
    };
    if c.attrs & attr::DIM != 0 {
        fg = jako_theme::draw::blend(bg, fg, 150);
    }
    if (c.attrs & attr::REVERSE != 0) != cursor {
        core::mem::swap(&mut fg, &mut bg);
    }
    if c.attrs & attr::HIDDEN != 0 {
        fg = bg;
    }
    (fg, bg)
}

/// The generated fallback of `cursor/default`: an arrow, white with a
/// black outline, its hotspot at the top-left.
/// Merge runs of pointer motion that arrived together into one record, so
/// a burst of mouse packets costs one frame instead of one each. `held` is
/// the buttons held before the first record. A record only joins the one
/// before it when both hold the same buttons and that one pressed none, so
/// a press still lands where its own packet put the pointer. Each delta is
/// first cut to the motion the screen's edges allow from `at` (on a
/// `w` × `h` screen, as [`Wm::pointer`] clamps), so the final position and
/// buttons are exactly those of handling every record.
fn coalesce(records: Vec<Record>, mut held: u8, mut at: (i32, i32), w: u32, h: u32) -> Vec<Record> {
    let (max_x, max_y) = (w as i32 - 1, h as i32 - 1);
    let mut out: Vec<Record> = Vec::with_capacity(records.len());
    // Whether the last record in `out` is a pointer record that may grow.
    let mut open = false;
    for r in records {
        if let Record::Pointer { buttons, dx, dy } = r {
            let to = (
                (at.0 + i32::from(dx)).clamp(0, max_x),
                (at.1 + i32::from(dy)).clamp(0, max_y),
            );
            // Within the screen, so it fits an i16 (the screen is under
            // 32768 pixels wide).
            let (dx, dy) = ((to.0 - at.0) as i16, (to.1 - at.1) as i16);
            at = to;
            let r = Record::Pointer { buttons, dx, dy };
            if open
                && let Some(Record::Pointer {
                    buttons: b,
                    dx: px,
                    dy: py,
                }) = out.last_mut()
                && *b == buttons
                && let (Some(x), Some(y)) = (px.checked_add(dx), py.checked_add(dy))
            {
                (*px, *py) = (x, y);
                continue;
            }
            open = buttons & !held == 0;
            held = buttons;
            out.push(r);
        } else {
            open = false;
            out.push(r);
        }
    }
    out
}

/// The smallest rectangle holding `a` and `b`, clipped to a `w` × `h`
/// screen.
fn bounding(a: Rect, b: Rect, w: u32, h: u32) -> Rect {
    let x0 = a.x.min(b.x).min(w);
    let y0 = a.y.min(b.y).min(h);
    let x1 = (a.x + a.w).max(b.x + b.w).min(w);
    let y1 = (a.y + a.h).max(b.y + b.h).min(h);
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

fn arrow() -> Image {
    const ROWS: [&str; 16] = [
        "X..........",
        "XX.........",
        "XOX........",
        "XOOX.......",
        "XOOOX......",
        "XOOOOX.....",
        "XOOOOOX....",
        "XOOOOOOX...",
        "XOOOOOOOX..",
        "XOOOOOOOOX.",
        "XOOOOOXXXXX",
        "XOOXOOX....",
        "XOX.XOOX...",
        "XX..XOOX...",
        "X....XOOX..",
        ".....XXX...",
    ];
    let mut px = Vec::new();
    for row in ROWS {
        for c in row.bytes() {
            px.push(match c {
                b'X' => 0xFF00_0000,
                b'O' => 0xFFFF_FFFF,
                _ => 0,
            });
        }
    }
    Image { w: 11, h: 16, px }
}

/// The desktop area's pixels for a style: `(pixels, stride)`.
fn background(st: &Style, w: u32, h: u32) -> (Vec<u32>, u32) {
    if let Some(img) = &st.wallpaper {
        return (img.px.iter().map(|p| p & 0x00FF_FFFF).collect(), img.w);
    }
    let (top, bottom) = (st.c(Color::Desktop), st.c(Color::Desktop2));
    if top == bottom {
        return (vec![top; w as usize], 0);
    }
    let mut px = vec![0u32; (w * h) as usize];
    Canvas::new(&mut px, w, h).gradient(Rect::new(0, 0, w, h), top, bottom);
    (px, w)
}

impl Wm {
    fn bar_h(&self) -> u32 {
        self.style.px(Size::Bar).min(self.h)
    }

    fn draw_bar(&mut self) {
        let st = &self.style;
        let r = Rect::new(0, 0, self.w, self.bar_h());
        self.bar.fill(r, st.c(Color::Bar));
        let mut status = [0u8; 256];
        let n = sys::undo_status(self.disp, &mut status).unwrap_or(0);
        let mut left = String::from("Jako   ");
        left.push_str(core::str::from_utf8(status.get(..n.min(256)).unwrap_or(&[])).unwrap_or(""));
        let secs = sys::clock(ClockId::Monotonic as u64).unwrap_or(0) / 1_000_000_000;
        let mut clock = String::new();
        let _ = write!(
            clock,
            "{:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        );
        let inset = st.px(Size::Inset);
        let y = r.h.saturating_sub(st.ui.line_height()) / 2;
        if !self.clock {
            clock.clear();
        }
        let clock_x = self.w.saturating_sub(st.ui.width(&clock) + inset);
        // Leave some room between the status and the clock.
        let left_clip = Rect {
            w: clock_x.saturating_sub(2 * inset),
            ..r
        };
        let fg = st.c(Color::BarText);
        let mut cv = self.bar.canvas();
        st.ui.draw(&mut cv, inset, y, &left, fg, left_clip);
        st.ui.draw(&mut cv, clock_x, y, &clock, fg, r);
        self.bar.present(self.disp, r, 0, 0);
        self.dirty = true;
    }

    /// Lay the windows out side by side.
    fn layout(&mut self) {
        let pad = self.style.px(Size::Pad);
        let bar = self.bar_h();
        let ws = self.ws;
        let n = self
            .wins
            .iter()
            .filter(|w| !w.placed && w.ws == ws)
            .count()
            .max(1) as u32;
        let width = self.w.saturating_sub(pad * (n + 1)) / n;
        let h = self.h.saturating_sub(bar + 2 * pad);
        for (i, win) in self
            .wins
            .iter_mut()
            .filter(|w| !w.placed && w.ws == ws)
            .enumerate()
        {
            win.at = Rect {
                x: pad + i as u32 * (width + pad),
                y: bar + pad,
                w: width,
                h,
            };
        }
    }

    /// The whole screen from state.
    fn draw_all(&mut self) {
        // Tile only when windows came or went, so a window the user moved
        // never makes the others jump.
        if core::mem::take(&mut self.retile) {
            self.layout();
        }
        let bar = self.bar_h();
        let below = display::rect(0, bar as u16, self.w as u16, (self.h - bar) as u16);
        if let Err(e) = sys::display_present(self.disp, &self.background, self.bg_stride, below) {
            println!("jwm: present: {e:?}");
        }
        self.draw_bar();
        let (disp, focus, ws) = (self.disp, self.focus, self.ws);
        let st = &self.style;
        for id in self.z.clone() {
            if let Some(win) = self.wins.iter_mut().find(|w| w.id == id && w.ws == ws) {
                let focused = focus == Some(win.id);
                win.draw_full(st, focused, disp);
            }
        }
        self.dirty = true;
    }

    /// The topmost window of the shown workspace at (`x`, `y`).
    fn window_at(&self, x: u32, y: u32) -> Option<u8> {
        self.z.iter().rev().copied().find(|id| {
            self.wins.iter().any(|w| {
                w.id == *id
                    && w.ws == self.ws
                    && x >= w.at.x
                    && y >= w.at.y
                    && x < w.at.x + w.at.w
                    && y < w.at.y + w.at.h
            })
        })
    }

    /// Draw the windows above `id` that overlap it again (after `id` drew
    /// part of itself on top of them).
    fn restack_above(&mut self, id: u8) {
        let Some(at) = self.wins.iter().find(|w| w.id == id).map(|w| w.at) else {
            return;
        };
        let above: Vec<u8> = self
            .z
            .iter()
            .skip_while(|z| **z != id)
            .skip(1)
            .copied()
            .collect();
        let (disp, focus, ws) = (self.disp, self.focus, self.ws);
        let st = &self.style;
        for a in above {
            if let Some(w) = self.wins.iter_mut().find(|w| w.id == a && w.ws == ws) {
                let o = w.at;
                let overlap =
                    o.x < at.x + at.w && at.x < o.x + o.w && o.y < at.y + at.h && at.y < o.y + o.h;
                if overlap {
                    w.draw_full(st, focus == Some(a), disp);
                }
            }
        }
    }

    fn raise(&mut self, id: u8) {
        self.z.retain(|z| *z != id);
        self.z.push(id);
    }

    fn set_focus(&mut self, id: Option<u8>) {
        if self.focus == id {
            return;
        }
        let before = core::mem::replace(&mut self.focus, id);
        self.focus_moved = true;
        if let Some(b) = before {
            self.draw_title_of(b);
        }
        if let Some(f) = id {
            self.draw_title_of(f);
        }
    }

    /// Send a code to window `id`'s client.
    fn tell(&self, id: u8, code: u16) {
        if let Some(k) = self.wins.iter().find(|w| w.id == id).and_then(|w| w.keys) {
            let _ = send(k, &code.to_le_bytes());
        }
    }

    /// A left press at the pointer (U3): raise and focus the window there,
    /// then close it, start a move or a resize, or click a widget.
    fn press(&mut self) {
        let (x, y) = (self.px as u32, self.py as u32);
        let Some(id) = self.window_at(x, y) else {
            return;
        };
        let was_top = self.z.last() == Some(&id);
        self.raise(id);
        self.set_focus(Some(id));
        let Some(w) = self.wins.iter().find(|w| w.id == id) else {
            return;
        };
        let (lx, ly) = (x - w.at.x, y - w.at.y);
        let inside = |r: Rect| lx >= r.x && ly >= r.y && lx < r.x + r.w && ly < r.y + r.h;
        let st = &self.style;
        let action = if inside(w.close_box(st)) {
            Some(Err(keys::CLOSE))
        } else if inside(w.title_bar(st)) {
            Some(Ok(DragMode::Move))
        } else if inside(w.grip()) {
            Some(Ok(DragMode::Resize))
        } else {
            w.ui.as_ref()
                .and_then(|tree| jako_ui::hit(tree, w.ui_area(st), &Win::jstyle(st), lx, ly))
                .map(|wid| Err(jako_ui::click_code(wid)))
        };
        let orig = w.at;
        match action {
            Some(Ok(mode)) => {
                self.drag = Some(Drag {
                    win: id,
                    mode,
                    from: (self.px, self.py),
                    orig,
                });
            }
            Some(Err(code)) => self.tell(id, code),
            None => {}
        }
        if !was_top {
            let (disp, st) = (self.disp, &self.style);
            if let Some(w) = self.wins.iter_mut().find(|w| w.id == id) {
                w.draw_full(st, true, disp);
            }
            self.dirty = true;
        }
    }

    /// The pointer moved during a drag.
    fn dragged(&mut self, d: Drag) {
        let (dx, dy) = (self.px - d.from.0, self.py - d.from.1);
        let bar = self.bar_h() as i32;
        let (sw, sh) = (self.w as i32, self.h as i32);
        let Some(w) = self.wins.iter_mut().find(|w| w.id == d.win) else {
            return;
        };
        let o = d.orig;
        let before = w.at;
        w.at = match d.mode {
            DragMode::Move => Rect::new(
                (o.x as i32 + dx).clamp(0, sw - 40) as u32,
                (o.y as i32 + dy).clamp(bar, sh - 20) as u32,
                o.w,
                o.h,
            ),
            DragMode::Resize => Rect::new(
                o.x,
                o.y,
                (o.w as i32 + dx).clamp(160, sw - o.x as i32) as u32,
                (o.h as i32 + dy).clamp(100, sh - o.y as i32) as u32,
            ),
        };
        w.placed = true;
        let after = w.at;
        if after == before {
            return;
        }
        // Only the window changed, and only where it was and where it is
        // now: repaint that box from the compositor's state instead of
        // the whole screen. A move keeps the window's pixels; a resize
        // paints them again at the new size.
        if (after.w, after.h) != (before.w, before.h) {
            let focused = self.focus == Some(d.win);
            w.paint_full(&self.style, focused);
        }
        let r = bounding(before, after, self.w, self.h);
        self.repaint(r, false);
    }

    /// The screen's pixels in `r` as the compositor's state says they are,
    /// without the cursor: the bar, the windows, the desktop.
    fn compose(&self, r: Rect) -> Vec<u32> {
        let bar = self.bar_h();
        let mut out = Vec::with_capacity((r.w * r.h) as usize);
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let p = if y < bar {
                    self.bar.px.get((y * self.bar.w + x) as usize).copied()
                } else if let Some(w) = self
                    .window_at(x, y)
                    .and_then(|id| self.wins.iter().find(|w| w.id == id))
                {
                    w.surf
                        .px
                        .get(((y - w.at.y) * w.surf.w + (x - w.at.x)) as usize)
                        .copied()
                } else if self.bg_stride == 0 {
                    self.background.get(x as usize).copied()
                } else {
                    self.background
                        .get(((y - bar) * self.bg_stride + x) as usize)
                        .copied()
                };
                out.push(p.unwrap_or(0));
            }
        }
        out
    }

    fn cursor_rect(&self) -> Rect {
        let x = self.px.max(0) as u32;
        let y = self.py.max(0) as u32;
        Rect::new(
            x,
            y,
            self.cursor.w.min(self.w.saturating_sub(x)),
            self.cursor.h.min(self.h.saturating_sub(y)),
        )
    }

    /// Put `r` back as the state says, with the cursor on top if it is
    /// there.
    fn repaint(&mut self, r: Rect, with_cursor: bool) {
        if r.w == 0 || r.h == 0 {
            return;
        }
        let mut px = self.compose(r);
        if with_cursor {
            let c = self.cursor_rect();
            let mut cv = Canvas::new(&mut px, r.w, r.h);
            cv.image(
                &self.cursor,
                c.x.saturating_sub(r.x),
                c.y.saturating_sub(r.y),
                Rect::new(0, 0, r.w, r.h),
            );
        }
        let rect = display::rect(r.x as u16, r.y as u16, r.w as u16, r.h as u16);
        if let Err(e) = sys::display_present(self.disp, &px, r.w, rect) {
            println!("jwm: present: {e:?}");
        }
        self.dirty = true;
    }

    fn draw_cursor(&mut self) {
        let r = self.cursor_rect();
        self.repaint(r, true);
    }

    /// The pointer moved (U2): move the cursor; a left press focuses the
    /// window under it.
    fn pointer(&mut self, buttons: u8, dx: i16, dy: i16) {
        let old = self.cursor_rect();
        self.px = (self.px + i32::from(dx)).clamp(0, self.w as i32 - 1);
        self.py = (self.py + i32::from(dy)).clamp(0, self.h as i32 - 1);
        let pressed = buttons & !self.buttons;
        self.buttons = buttons;
        if buttons & 1 == 0 {
            self.drag = None;
        }
        if pressed & 1 != 0 {
            self.press();
        } else if let Some(d) = self.drag {
            self.dragged(d);
        }
        self.repaint(old, false);
        self.draw_cursor();
    }

    fn mark(&mut self) {
        if core::mem::take(&mut self.dirty) {
            self.frames += 1;
            let _ = sys::mark(1, self.frames);
        }
    }

    /// Whether the focused window shows a cell grid (a terminal, U5).
    fn focused_is_terminal(&self) -> bool {
        self.focus
            .and_then(|f| self.wins.iter().find(|w| w.id == f))
            .is_some_and(|w| w.grid.is_some())
    }

    fn index_of(&self, win: u8) -> Option<usize> {
        self.wins.iter().position(|w| w.id == win)
    }

    fn draw_title_of(&mut self, win: u8) {
        let (disp, focus) = (self.disp, self.focus);
        let st = &self.style;
        let ws = self.ws;
        if let Some(w) = self.wins.iter_mut().find(|w| w.id == win && w.ws == ws) {
            w.draw_title(st, focus == Some(win), disp);
            self.dirty = true;
        }
        self.restack_above(win);
    }

    fn event(&mut self, code: u16) -> Result<(), Errno> {
        match code {
            keys::REDRAW => self.draw_all(),
            keys::TICK => self.draw_bar(),
            k if (keys::LAUNCH..keys::LAUNCH + keys::APPS.len() as u16).contains(&k) => {
                if let Some((name, _)) = keys::APPS.get(usize::from(k - keys::LAUNCH))
                    && let Err(e) = sys::launch(self.disp, name)
                {
                    println!("jwm: launch {name}: {e:?}");
                }
            }
            k if (keys::WORKSPACE..keys::WORKSPACE + 4).contains(&k) => {
                self.ws = (k - keys::WORKSPACE + 1) as u8;
                self.retile = true;
                self.drag = None;
                let ws = self.ws;
                let top = self
                    .z
                    .iter()
                    .rev()
                    .copied()
                    .find(|id| self.wins.iter().any(|w| w.id == *id && w.ws == ws));
                self.focus = top;
                self.draw_all();
            }
            // Tab moves the focus, except in a terminal, which takes it;
            // Alt+Tab moves it everywhere (U5).
            k if keys::split(k).0 == keys::TAB
                && (k & keys::ALT != 0 || !self.focused_is_terminal()) =>
            {
                let old = self.focus;
                let ws = self.ws;
                let mine: Vec<u8> = self
                    .wins
                    .iter()
                    .filter(|w| w.ws == ws)
                    .map(|w| w.id)
                    .collect();
                let next = match old.and_then(|f| mine.iter().position(|&m| m == f)) {
                    Some(i) => mine.get((i + 1) % mine.len()).copied(),
                    None => mine.first().copied(),
                };
                self.focus = next;
                self.focus_moved = true;
                if let Some(o) = old {
                    self.draw_title_of(o);
                }
                if let Some(f) = self.focus {
                    self.draw_title_of(f);
                }
                self.draw_bar();
            }
            code => {
                let target = self
                    .focus
                    .and_then(|f| self.index_of(f))
                    .and_then(|i| self.wins.get(i))
                    .and_then(|w| w.keys);
                if let Some(k) = target {
                    send(k, &code.to_le_bytes())?;
                }
                // A key is a new undo step: the status changed.
                self.draw_bar();
            }
        }
        Ok(())
    }

    /// Read the desktop settings again and apply what changed (U4): a new
    /// theme restyles everything; the clock shows or hides.
    fn apply_settings(&mut self) -> Result<(), Errno> {
        let (theme, clock) = settings();
        self.clock = clock;
        if theme != self.theme {
            let style = Style::load(&theme, self.w, self.h);
            let bar_h = style.px(Size::Bar).min(self.h);
            sys::display_volatile(self.disp, display::rect(0, 0, self.w as u16, bar_h as u16))?;
            let (background, bg_stride) = background(&style, self.w, self.h - bar_h);
            self.cursor = style.cursor.clone().unwrap_or_else(arrow);
            self.style = style;
            self.background = background;
            self.bg_stride = bg_stride;
            self.bar = Surface::new(self.w, bar_h);
            self.theme = theme;
            // Every window's surfaces are drawn again in the new style.
            for w in &mut self.wins {
                w.surf = Surface::default();
                w.rows.clear();
            }
            self.retile = true;
        }
        self.draw_all();
        Ok(())
    }

    fn message(&mut self, m: Msg) -> Result<(), Errno> {
        match m {
            Msg::Hello { win, title } => {
                let keys = sys::pipe_open(&key_pipe(win)).ok();
                match self.index_of(win) {
                    Some(i) => {
                        if let Some(w) = self.wins.get_mut(i) {
                            w.title = title;
                            w.keys = keys;
                        }
                    }
                    None => {
                        let at = self.wins.partition_point(|w| w.id < win);
                        self.wins.insert(
                            at,
                            Win {
                                id: win,
                                title,
                                text: String::new(),
                                keys,
                                surf: Surface::default(),
                                at: Rect {
                                    x: 0,
                                    y: 0,
                                    w: 0,
                                    h: 0,
                                },
                                rows: Vec::new(),
                                ui: None,
                                grid: None,
                                told: (0, 0),
                                placed: false,
                                ws: self.ws,
                            },
                        );
                        self.z.push(win);
                        self.retile = true;
                        // An app started from the desktop (U4) gets the
                        // focus; the boot programs leave it on the first.
                        if win > 2 {
                            self.focus = Some(win);
                            self.focus_moved = true;
                        }
                    }
                }
                if !self.focus_moved {
                    self.focus = self.wins.first().map(|w| w.id);
                }
                self.draw_all();
            }
            Msg::Text { win, text } => {
                let disp = self.disp;
                let st = &self.style;
                let ws = self.ws;
                if let Some(w) = self.wins.iter_mut().find(|w| w.id == win) {
                    w.text = text;
                    if w.ws == ws {
                        w.draw_rows(st, disp);
                        self.dirty = true;
                    }
                }
                self.restack_above(win);
            }
            Msg::Ui { win, tree } => {
                let disp = self.disp;
                let st = &self.style;
                let ws = self.ws;
                if let Some(w) = self.wins.iter_mut().find(|w| w.id == win) {
                    w.ui = jako_ui::decode(&tree);
                    if w.ws == ws {
                        if w.rows.is_empty() && w.surf.w == 0 {
                            // Not drawn yet: `draw_all` will.
                        } else {
                            w.draw_rows(st, disp);
                        }
                        self.dirty = true;
                    }
                }
                self.restack_above(win);
            }
            Msg::Grid { win, update } => {
                let disp = self.disp;
                let st = &self.style;
                let ws = self.ws;
                if let Some(w) = self.wins.iter_mut().find(|w| w.id == win) {
                    let first = w.grid.is_none();
                    let rows = w
                        .grid
                        .get_or_insert_with(|| Screen::new(1, 1))
                        .apply(&update);
                    if first {
                        // Its size in cells, now that it is a terminal.
                        w.tell_size(st);
                    }
                    if w.ws == ws
                        && w.surf.w != 0
                        && let Some(rows) = rows
                    {
                        w.draw_grid_rows(st, &rows, disp);
                        self.dirty = true;
                    }
                }
                self.restack_above(win);
            }
            Msg::Settings { .. } => self.apply_settings()?,
            Msg::Bye { win } => {
                if let Some(i) = self.index_of(win) {
                    self.wins.remove(i);
                }
                self.z.retain(|z| *z != win);
                self.retile = true;
                if self.drag.is_some_and(|d| d.win == win) {
                    self.drag = None;
                }
                if self.focus == Some(win) {
                    self.focus = self.wins.first().map(|w| w.id);
                }
                self.draw_all();
            }
        }
        Ok(())
    }
}

fn run() -> Result<(), Errno> {
    let disp = handles::DISPLAY;
    let (w, h) = sys::display_info(disp)?;
    let wm = sys::pipe_open(keys::WM_PIPE)?;
    let mut args = [0u8; 256];
    let n = sys::args(&mut args).unwrap_or(0);
    let args = core::str::from_utf8(args.get(..n).unwrap_or(&[])).unwrap_or("");
    // A theme named on the command line wins over the settings (U1 tests,
    // `cargo xtask run --theme`).
    let (configured, clock) = settings();
    let name = args
        .split_whitespace()
        .nth(1)
        .filter(|t| jako_theme::theme_name_ok(t))
        .map_or(configured, String::from);
    let style = Style::load(&name, w, h);
    let bar_h = style.px(Size::Bar).min(h);
    sys::display_volatile(disp, display::rect(0, 0, w as u16, bar_h as u16))?;
    let (background, bg_stride) = background(&style, w, h - bar_h);
    let cursor = style.cursor.clone().unwrap_or_else(arrow);
    let mut s = Wm {
        disp,
        w,
        h,
        style,
        bar: Surface::new(w, bar_h),
        background,
        bg_stride,
        wins: Vec::new(),
        focus: None,
        focus_moved: false,
        dirty: false,
        frames: 0,
        px: w as i32 / 2,
        py: h as i32 / 2,
        buttons: 0,
        cursor,
        z: Vec::new(),
        ws: 1,
        drag: None,
        retile: true,
        theme: name,
        clock,
    };
    s.draw_all();
    s.draw_cursor();
    s.mark();
    let mut pending = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = sys::read(wm, &mut buf)?;
        pending.extend_from_slice(buf.get(..n).unwrap_or(&[]));
        let records = coalesce(parse(&mut pending), s.buttons, (s.px, s.py), s.w, s.h);
        for record in records {
            match record {
                Record::Event(code) => s.event(code)?,
                Record::Pointer { buttons, dx, dy } => s.pointer(buttons, dx, dy),
                Record::Msg(m) => s.message(m)?,
            }
        }
        if s.dirty {
            // Whatever was drawn may have covered the cursor.
            s.draw_cursor();
        }
        s.mark();
    }
}

fn main() -> u64 {
    match run() {
        Ok(()) => 0,
        Err(e) => {
            println!("jwm: {e:?}");
            1
        }
    }
}
