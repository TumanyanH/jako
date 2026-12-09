// SPDX-License-Identifier: GPL-2.0-only
//! `jterm`: the terminal (U5).
//!
//! It starts a program on a pseudo-terminal (`sys::pty_spawn`): by default
//! `/bin/bash` in the Linux view, or the program named after the window
//! number (`jterm 3 /bin/hello.wasm`). A native program runs in the native
//! view with the pty as its console. What the program writes goes through
//! `jako_vt::Term`, and the rows that changed go to the compositor as
//! cell-grid updates (`jako_vt::wire`). Keys become the bytes xterm sends.
//!
//! The compositor tells the window's size in cells (`keys::RESIZE`); the
//! terminal resizes and tells the pty, whose program gets `SIGWINCH`.
//!
//! The app waits on one thing, its key pipe: the kernel posts
//! `keys::PTY_READY` there when the pty has output, so keys and output
//! arrive in one queue. The screen is sent once the queue is empty. When
//! the program's side closes (it exited), the window closes.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use jako_abi::{Errno, Handle, keys};
use jako_desk::Client;
use jako_rt::{println, sys};
use jako_vt::wire::{Screen, updates};
use jako_vt::{Key, Mods, Term};

jako_rt::entry!(main);

/// The program a terminal starts without one named.
const SHELL: &str = "/bin/bash";
/// The size before the compositor tells the real one.
const START: (u16, u16) = (80, 24);
/// The largest update sent at once (the compositor's messages are at most
/// `jako_desk::MAX_PAYLOAD`).
const UPDATE_MAX: usize = 6 * 1024;
/// How long a write waits for room in the pty.
const IDLE_NS: u64 = 1_000_000;

/// `code` (a key code with its modifier bits) as the terminal's key.
fn key_of(code: u16) -> Option<(Key, Mods)> {
    let (base, bits) = keys::split(code);
    let mods = Mods {
        shift: bits & keys::SHIFT != 0,
        ctrl: bits & keys::CTRL != 0,
        alt: bits & keys::ALT != 0,
    };
    let key = match base {
        keys::ENTER => Key::Enter,
        keys::BACKSPACE => Key::Backspace,
        keys::TAB if mods.shift => {
            return Some((Key::BackTab, Mods::default()));
        }
        keys::TAB => Key::Tab,
        keys::ESCAPE => Key::Escape,
        keys::UP => Key::Up,
        keys::DOWN => Key::Down,
        keys::LEFT => Key::Left,
        keys::RIGHT => Key::Right,
        keys::HOME => Key::Home,
        keys::END => Key::End,
        keys::PAGE_UP => Key::PageUp,
        keys::PAGE_DOWN => Key::PageDown,
        keys::INSERT => Key::Insert,
        keys::DELETE => Key::Delete,
        k if (keys::F8..keys::F8 + 4).contains(&k) => Key::F(8 + (k - keys::F8) as u8),
        k if (0x20..0x7F).contains(&k) => Key::Char(char::from(k as u8)),
        _ => return None,
    };
    Some((key, mods))
}

struct Session {
    client: Client,
    term: Term,
    sent: Screen,
    master: Handle,
    title: String,
}

impl Session {
    /// Write all of `bytes` to the program.
    fn to_program(&self, mut bytes: &[u8]) -> Result<(), Errno> {
        while !bytes.is_empty() {
            match sys::write(self.master, bytes) {
                Ok(0) => return Ok(()),
                Ok(n) => bytes = bytes.get(n..).unwrap_or(&[]),
                Err(Errno::Again) => sys::sleep(IDLE_NS)?,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Send the compositor what changed, and a new title.
    fn show(&mut self) -> Result<(), Errno> {
        for u in updates(&self.term, &mut self.sent, UPDATE_MAX) {
            self.client.show_grid(u)?;
        }
        if self.term.title() != self.title {
            self.title = String::from(self.term.title());
            let t = if self.title.is_empty() {
                "terminal"
            } else {
                self.title.as_str()
            };
            self.client.retitle(t)?;
        }
        Ok(())
    }

    /// Handle one key code. Returns false when the window closes.
    fn key(&mut self, code: u16) -> Result<bool, Errno> {
        match code {
            keys::CLOSE => return Ok(false),
            keys::RESIZE => {
                let cols = self.next_code()?;
                let rows = self.next_code()?;
                if cols > 0 && rows > 0 && (cols, rows) != (self.term.cols(), self.term.rows()) {
                    self.term.resize(cols, rows);
                    sys::pty_size(self.master, cols, rows)?;
                }
            }
            code => {
                if let Some((k, m)) = key_of(code) {
                    let bytes = self.term.key(k, m);
                    self.to_program(&bytes)?;
                }
            }
        }
        Ok(true)
    }

    /// The code after a `RESIZE` (the compositor sends all three at once).
    fn next_code(&mut self) -> Result<u16, Errno> {
        self.client.key()
    }

    /// Read everything the program wrote. Returns false once its side is
    /// closed.
    fn drain(&mut self, buf: &mut [u8]) -> Result<bool, Errno> {
        loop {
            match sys::read(self.master, buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.term.feed(buf.get(..n).unwrap_or(&[]));
                    let replies = self.term.take_replies();
                    if !replies.is_empty() {
                        self.to_program(&replies)?;
                    }
                }
                Err(Errno::Again) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }
}

fn run(win: u8, cmd: &str) -> Result<(), Errno> {
    let client = Client::connect(win, "terminal")?;
    let (cols, rows) = START;
    let master = match sys::pty_spawn(cmd, cols, rows, client.key_handle()) {
        Ok(m) => m,
        Err(e) => {
            println!("jterm: {cmd}: {e:?}");
            let _ = client.bye();
            return Err(e);
        }
    };
    let mut s = Session {
        client,
        term: Term::new(cols, rows),
        sent: Screen::new(1, 1),
        master,
        title: String::new(),
    };
    s.show()?;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let code = s.client.key()?;
        let open = if code == keys::PTY_READY {
            s.drain(&mut buf)?
        } else {
            s.key(code)?
        };
        if !open {
            s.show()?;
            return s.client.bye();
        }
        // Draw once everything queued is handled.
        if !s.client.key_waiting()? {
            s.show()?;
        }
    }
}

fn main() -> u64 {
    let args = jako_rt::args();
    let mut words = args.split_whitespace();
    let _ = words.next();
    let win = words.next().and_then(|w| w.parse().ok()).unwrap_or(1);
    let rest: alloc::vec::Vec<&str> = words.collect();
    let cmd = if rest.is_empty() {
        String::from(SHELL)
    } else {
        rest.join(" ")
    };
    match run(win, &cmd) {
        Ok(()) => 0,
        Err(e) => {
            println!("jterm: {e:?}");
            1
        }
    }
}
