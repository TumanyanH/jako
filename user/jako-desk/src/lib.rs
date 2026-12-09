// SPDX-License-Identifier: GPL-2.0-only
//! The M8c desktop: what the compositor (`jwm`) and its clients (`jsh`,
//! `jnote`) share.
//!
//! # The `wm` pipe
//! Everything the compositor learns arrives on one pipe,
//! [`jako_abi::keys::WM_PIPE`], as whole records (pipe writes are
//! all-or-nothing):
//! - from the kernel, input events: `[0xFF, 0, code lo, code hi]`, and
//!   pointer moves: `[0xFE, buttons, dx lo, dx hi, dy lo, dy hi]` (U2);
//! - from clients, window messages: `[0xC1, kind, window, len lo, len hi,
//!   payload...]`, see [`Msg`].
//!
//! Keys for a client go to its own pipe `key.<window>` as 2-byte codes.
//!
//! Everything a client shows is its window text, sent whole on every
//! change. The compositor keeps it and can always redraw the screen from
//! its own state, which is what undo needs after a restore.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, Handle, keys};
use jako_rt::sys;

/// First byte of a client message.
pub const MSG: u8 = 0xC1;
/// Header size of a client message.
pub const MSG_HEADER: usize = 5;
/// Largest payload.
pub const MAX_PAYLOAD: usize = 8 * 1024;

/// A client message to the compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// Open (or retitle) window `win`.
    Hello { win: u8, title: String },
    /// The window's whole text.
    Text { win: u8, text: String },
    /// The window closes (its client exits).
    Bye { win: u8 },
    /// The window's content as a widget tree (U3, `jako_ui::encode`).
    Ui { win: u8, tree: Vec<u8> },
    /// The desktop settings changed: read `desktop.conf` again (U4).
    Settings { win: u8 },
    /// The window's content as a cell grid: one update of
    /// `jako_vt::wire` (U5, the terminal).
    Grid { win: u8, update: Vec<u8> },
}

/// One record from the `wm` pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// An input event from the kernel.
    Event(u16),
    /// The pointer moved by (`dx`, `dy`), with `buttons` held (U2).
    Pointer {
        /// Bit 0 left, bit 1 right, bit 2 middle.
        buttons: u8,
        /// Horizontal move in pixels.
        dx: i16,
        /// Vertical move in pixels (down is positive).
        dy: i16,
    },
    /// A message from a client.
    Msg(Msg),
}

impl Msg {
    /// The wire form.
    pub fn encode(&self) -> Vec<u8> {
        let (kind, win, payload) = match self {
            Msg::Hello { win, title } => (1u8, *win, title.as_bytes()),
            Msg::Text { win, text } => (2, *win, text.as_bytes()),
            Msg::Bye { win } => (3, *win, &[][..]),
            Msg::Ui { win, tree } => (4, *win, tree.as_slice()),
            Msg::Settings { win } => (5, *win, &[][..]),
            Msg::Grid { win, update } => (6, *win, update.as_slice()),
        };
        let payload = payload.get(..payload.len().min(MAX_PAYLOAD)).unwrap_or(&[]);
        let mut out = Vec::with_capacity(MSG_HEADER + payload.len());
        let [lo, hi] = (payload.len() as u16).to_le_bytes();
        out.extend_from_slice(&[MSG, kind, win, lo, hi]);
        out.extend_from_slice(payload);
        out
    }
}

/// Split complete records off the front of `buf`; a partial record stays.
/// Garbage (a byte that starts no record) is skipped.
pub fn parse(buf: &mut Vec<u8>) -> Vec<Record> {
    let mut out = Vec::new();
    let mut at = 0;
    loop {
        let rest = buf.get(at..).unwrap_or(&[]);
        match rest.first() {
            None => break,
            Some(&keys::EVENT) => {
                let Some(r) = rest.get(..keys::EVENT_LEN) else {
                    break;
                };
                out.push(Record::Event(u16::from_le_bytes([r[2], r[3]])));
                at += keys::EVENT_LEN;
            }
            Some(&keys::POINTER) => {
                let Some(r) = rest.get(..keys::POINTER_LEN) else {
                    break;
                };
                out.push(Record::Pointer {
                    buttons: r[1],
                    dx: i16::from_le_bytes([r[2], r[3]]),
                    dy: i16::from_le_bytes([r[4], r[5]]),
                });
                at += keys::POINTER_LEN;
            }
            Some(&MSG) => {
                let Some(h) = rest.get(..MSG_HEADER) else {
                    break;
                };
                let len = usize::from(u16::from_le_bytes([h[3], h[4]]));
                let Some(payload) = rest.get(MSG_HEADER..MSG_HEADER + len) else {
                    break;
                };
                let (kind, win) = (h[1], h[2]);
                if kind == 4 {
                    out.push(Record::Msg(Msg::Ui {
                        win,
                        tree: payload.to_vec(),
                    }));
                    at += MSG_HEADER + len;
                    continue;
                }
                if kind == 6 {
                    out.push(Record::Msg(Msg::Grid {
                        win,
                        update: payload.to_vec(),
                    }));
                    at += MSG_HEADER + len;
                    continue;
                }
                let text = String::from_utf8_lossy(payload).into_owned();
                match kind {
                    1 => out.push(Record::Msg(Msg::Hello { win, title: text })),
                    2 => out.push(Record::Msg(Msg::Text { win, text })),
                    3 => out.push(Record::Msg(Msg::Bye { win })),
                    5 => out.push(Record::Msg(Msg::Settings { win })),
                    _ => {}
                }
                at += MSG_HEADER + len;
            }
            Some(_) => at += 1,
        }
    }
    buf.drain(..at);
    out
}

/// Write a whole record to a pipe, waiting while it is full.
pub fn send(pipe: Handle, bytes: &[u8]) -> Result<(), Errno> {
    loop {
        match sys::write(pipe, bytes) {
            Ok(_) => return Ok(()),
            Err(Errno::Again) => sys::sleep(1_000_000)?,
            Err(e) => return Err(e),
        }
    }
}

/// Read a whole file from the root filesystem.
pub fn read_file(path: &str) -> Result<Vec<u8>, Errno> {
    let h = sys::open(jako_abi::handles::ROOT, path, 0)?;
    let mut out = Vec::new();
    let mut buf = alloc::vec![0u8; 64 * 1024];
    let r = loop {
        match sys::read(h, &mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => out.extend_from_slice(buf.get(..n).unwrap_or(&[])),
            Err(e) => break Err(e),
        }
    };
    let _ = sys::close(h);
    r.map(|()| out)
}

/// Write `data` as the whole of file `path` (created if missing).
pub fn write_file(path: &str, data: &[u8]) -> Result<(), Errno> {
    use jako_abi::open_flags as f;
    let h = sys::open(
        jako_abi::handles::ROOT,
        path,
        f::WRITE | f::CREATE | f::TRUNCATE,
    )?;
    let mut rest = data;
    let r = loop {
        if rest.is_empty() {
            break Ok(());
        }
        match sys::write(h, rest) {
            Ok(0) => break Err(Errno::NoSpace),
            Ok(n) => rest = rest.get(n..).unwrap_or(&[]),
            Err(e) => break Err(e),
        }
    };
    let _ = sys::close(h);
    r
}

/// Make directory `path` and its missing parents.
pub fn make_dirs(path: &str) -> Result<(), Errno> {
    use jako_abi::open_flags as f;
    let mut at = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        at.push('/');
        at.push_str(part);
        let h = sys::open(jako_abi::handles::ROOT, &at, f::DIRECTORY | f::CREATE)?;
        let _ = sys::close(h);
    }
    Ok(())
}

/// The entries of directory `path`: `(name, is a directory)`, sorted by
/// name.
pub fn list_dir(path: &str) -> Result<Vec<(String, bool)>, Errno> {
    let dir = sys::open(
        jako_abi::handles::ROOT,
        path,
        jako_abi::open_flags::DIRECTORY,
    )?;
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    let mut i = 0;
    let r = loop {
        match sys::readdir(dir, i, &mut buf) {
            Ok(Some((h, name))) => {
                out.push((String::from(name), h.kind == jako_abi::FileKind::Directory));
                i += 1;
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    let _ = sys::close(dir);
    r?;
    out.sort();
    Ok(out)
}

/// Copy the tree at `from` to `to` (made if missing; files there are
/// overwritten).
pub fn copy_tree(from: &str, to: &str) -> Result<(), Errno> {
    make_dirs(to)?;
    for (name, dir) in list_dir(from)? {
        let (src, dst) = (
            alloc::format!("{from}/{name}"),
            alloc::format!("{to}/{name}"),
        );
        if dir {
            copy_tree(&src, &dst)?;
        } else {
            write_file(&dst, &read_file(&src)?)?;
        }
    }
    Ok(())
}

/// Remove everything inside directory `path` (not `path` itself).
pub fn clear_dir(path: &str) -> Result<(), Errno> {
    for (name, dir) in list_dir(path)? {
        let p = alloc::format!("{path}/{name}");
        if dir {
            clear_dir(&p)?;
        }
        sys::unlink(jako_abi::handles::ROOT, &p)?;
    }
    Ok(())
}

/// The name of window `win`'s key pipe.
pub fn key_pipe(win: u8) -> String {
    alloc::format!("key.{win}")
}

/// A client's connection: its window number, the `wm` pipe and its key
/// pipe.
#[derive(Debug)]
pub struct Client {
    /// The window number.
    pub win: u8,
    wm: Handle,
    keys: Handle,
    pending: Vec<u8>,
}

impl Client {
    /// Connect as window `win` with `title`.
    pub fn connect(win: u8, title: &str) -> Result<Self, Errno> {
        let wm = sys::pipe_open(keys::WM_PIPE)?;
        let keys = sys::pipe_open(&key_pipe(win))?;
        send(
            wm,
            &Msg::Hello {
                win,
                title: String::from(title),
            }
            .encode(),
        )?;
        Ok(Self {
            win,
            wm,
            keys,
            pending: Vec::new(),
        })
    }

    /// Show `text` as the window's content.
    pub fn show(&self, text: &str) -> Result<(), Errno> {
        send(
            self.wm,
            &Msg::Text {
                win: self.win,
                text: String::from(text),
            }
            .encode(),
        )
    }

    /// Show a widget tree as the window's content (U3).
    pub fn show_ui(&self, tree: &jako_ui::Node) -> Result<(), Errno> {
        send(
            self.wm,
            &Msg::Ui {
                win: self.win,
                tree: jako_ui::encode(tree),
            }
            .encode(),
        )
    }

    /// Send one cell-grid update as the window's content (U5).
    pub fn show_grid(&self, update: Vec<u8>) -> Result<(), Errno> {
        send(
            self.wm,
            &Msg::Grid {
                win: self.win,
                update,
            }
            .encode(),
        )
    }

    /// Retitle the window.
    pub fn retitle(&self, title: &str) -> Result<(), Errno> {
        send(
            self.wm,
            &Msg::Hello {
                win: self.win,
                title: String::from(title),
            }
            .encode(),
        )
    }

    /// Tell the compositor the desktop settings changed (U4).
    pub fn settings_changed(&self) -> Result<(), Errno> {
        send(self.wm, &Msg::Settings { win: self.win }.encode())
    }

    /// Close the window.
    pub fn bye(&self) -> Result<(), Errno> {
        send(self.wm, &Msg::Bye { win: self.win }.encode())
    }

    /// The key pipe, for the kernel to post notices to (U5).
    pub fn key_handle(&self) -> Handle {
        self.keys
    }

    /// Whether a key is waiting.
    pub fn key_waiting(&self) -> Result<bool, Errno> {
        Ok(self.pending.len() >= 2 || sys::fstat(self.keys)?.size > 0)
    }

    /// The next key if one is waiting (never blocks, U5).
    pub fn try_key(&mut self) -> Result<Option<u16>, Errno> {
        if self.pending.len() < 2 && sys::fstat(self.keys)?.size > 0 {
            let mut buf = [0u8; 256];
            let n = sys::read(self.keys, &mut buf)?;
            self.pending.extend_from_slice(buf.get(..n).unwrap_or(&[]));
        }
        if self.pending.len() < 2 {
            return Ok(None);
        }
        let code = u16::from_le_bytes([self.pending[0], self.pending[1]]);
        self.pending.drain(..2);
        Ok(Some(code))
    }

    /// The next key (blocks).
    pub fn key(&mut self) -> Result<u16, Errno> {
        while self.pending.len() < 2 {
            let mut buf = [0u8; 64];
            let n = sys::read(self.keys, &mut buf)?;
            self.pending.extend_from_slice(buf.get(..n).unwrap_or(&[]));
        }
        let code = u16::from_le_bytes([self.pending[0], self.pending[1]]);
        self.pending.drain(..2);
        Ok(code)
    }
}
