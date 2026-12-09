// SPDX-License-Identifier: GPL-2.0-only
//! The terminal line discipline (M9d): what sits between a terminal's
//! two sides. For a pty the *master* is the terminal emulator's end, the
//! *slave* the program's.
//!
//! Bytes typed into the master go through [`Tty::input`]:
//! - input mapping (`ICRNL`, `INLCR`, `IGNCR`, `ISTRIP`);
//! - signal characters with `ISIG` (`^C` `SIGINT`, `^\` `SIGQUIT`, `^Z`
//!   `SIGTSTP`), returned for the kernel to post to the foreground group;
//! - canonical editing with `ICANON` (erase, word erase, line kill, end of
//!   file): the program reads whole lines;
//! - echo (`ECHO`, `ECHOE`, `ECHOK`, `ECHONL`, `ECHOCTL`) back to the
//!   master.
//!
//! Bytes the program writes go through [`Tty::output`] (`OPOST` with
//! `ONLCR`, `OCRNL`). Reads follow `VMIN`/`VTIME` in non-canonical mode
//! ([`Tty::read`] reports how much may be taken now; timing is the
//! kernel's). The layout of `struct termios` (the kernel's, 36 bytes) and
//! `struct winsize` are those of the `TCGETS`/`TIOCGWINSZ` ioctls.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// `c_iflag` bits.
pub mod iflag {
    #![allow(missing_docs)]
    pub const IGNBRK: u32 = 0o1;
    pub const BRKINT: u32 = 0o2;
    pub const ISTRIP: u32 = 0o40;
    pub const INLCR: u32 = 0o100;
    pub const IGNCR: u32 = 0o200;
    pub const ICRNL: u32 = 0o400;
    pub const IXON: u32 = 0o2000;
    pub const IMAXBEL: u32 = 0o20000;
    pub const IUTF8: u32 = 0o40000;
}

/// `c_oflag` bits.
pub mod oflag {
    #![allow(missing_docs)]
    pub const OPOST: u32 = 0o1;
    pub const ONLCR: u32 = 0o4;
    pub const OCRNL: u32 = 0o10;
}

/// `c_lflag` bits.
pub mod lflag {
    #![allow(missing_docs)]
    pub const ISIG: u32 = 0o1;
    pub const ICANON: u32 = 0o2;
    pub const ECHO: u32 = 0o10;
    pub const ECHOE: u32 = 0o20;
    pub const ECHOK: u32 = 0o40;
    pub const ECHONL: u32 = 0o100;
    pub const NOFLSH: u32 = 0o200;
    pub const TOSTOP: u32 = 0o400;
    pub const ECHOCTL: u32 = 0o1000;
    pub const ECHOKE: u32 = 0o4000;
    pub const IEXTEN: u32 = 0o100000;
}

/// `c_cc` indices.
pub mod cc {
    #![allow(missing_docs)]
    pub const VINTR: usize = 0;
    pub const VQUIT: usize = 1;
    pub const VERASE: usize = 2;
    pub const VKILL: usize = 3;
    pub const VEOF: usize = 4;
    pub const VTIME: usize = 5;
    pub const VMIN: usize = 6;
    pub const VSTART: usize = 8;
    pub const VSTOP: usize = 9;
    pub const VSUSP: usize = 10;
    pub const VEOL: usize = 11;
    pub const VREPRINT: usize = 12;
    pub const VWERASE: usize = 14;
    pub const VLNEXT: usize = 15;
    pub const VEOL2: usize = 16;
    /// Entries in the kernel's `c_cc`.
    pub const NCCS: usize = 19;
}

/// The size of the kernel's `struct termios`.
pub const TERMIOS_SIZE: usize = 36;

/// `struct termios` as the `TCGETS` family reads and writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Termios {
    /// Input modes.
    pub iflag: u32,
    /// Output modes.
    pub oflag: u32,
    /// Control modes (kept, not interpreted).
    pub cflag: u32,
    /// Local modes.
    pub lflag: u32,
    /// Line discipline number (0).
    pub line: u8,
    /// Control characters.
    pub cc: [u8; cc::NCCS],
}

impl Default for Termios {
    /// What a new Linux terminal starts with (`stty sane`).
    fn default() -> Termios {
        let mut c = [0u8; cc::NCCS];
        c[cc::VINTR] = 0x03;
        c[cc::VQUIT] = 0x1C;
        c[cc::VERASE] = 0x7F;
        c[cc::VKILL] = 0x15;
        c[cc::VEOF] = 0x04;
        c[cc::VMIN] = 1;
        c[cc::VSTART] = 0x11;
        c[cc::VSTOP] = 0x13;
        c[cc::VSUSP] = 0x1A;
        c[cc::VREPRINT] = 0x12;
        c[cc::VWERASE] = 0x17;
        c[cc::VLNEXT] = 0x16;
        Termios {
            iflag: iflag::ICRNL | iflag::IXON | iflag::IMAXBEL | iflag::IUTF8 | iflag::BRKINT,
            oflag: oflag::OPOST | oflag::ONLCR,
            // B38400 | CS8 | CREAD | HUPCL
            cflag: 0o277,
            lflag: lflag::ISIG
                | lflag::ICANON
                | lflag::ECHO
                | lflag::ECHOE
                | lflag::ECHOK
                | lflag::ECHOCTL
                | lflag::ECHOKE
                | lflag::IEXTEN,
            line: 0,
            cc: c,
        }
    }
}

impl Termios {
    /// The 36-byte form.
    pub fn encode(&self) -> [u8; TERMIOS_SIZE] {
        let mut b = [0u8; TERMIOS_SIZE];
        for (i, v) in [self.iflag, self.oflag, self.cflag, self.lflag]
            .into_iter()
            .enumerate()
        {
            if let Some(d) = b.get_mut(i * 4..i * 4 + 4) {
                d.copy_from_slice(&v.to_le_bytes());
            }
        }
        b[16] = self.line;
        b[17..17 + cc::NCCS].copy_from_slice(&self.cc);
        b
    }

    /// From the 36-byte form (`None` if too short).
    pub fn decode(b: &[u8]) -> Option<Termios> {
        let w = |i: usize| -> Option<u32> {
            Some(u32::from_le_bytes(
                b.get(i * 4..i * 4 + 4)?.try_into().ok()?,
            ))
        };
        let mut c = [0u8; cc::NCCS];
        c.copy_from_slice(b.get(17..17 + cc::NCCS)?);
        Some(Termios {
            iflag: w(0)?,
            oflag: w(1)?,
            cflag: w(2)?,
            lflag: w(3)?,
            line: *b.get(16)?,
            cc: c,
        })
    }

    fn l(&self, f: u32) -> bool {
        self.lflag & f != 0
    }
}

/// `struct winsize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Winsize {
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
    /// Width in pixels (unused, kept).
    pub xpixel: u16,
    /// Height in pixels.
    pub ypixel: u16,
}

impl Default for Winsize {
    fn default() -> Winsize {
        Winsize {
            rows: 24,
            cols: 80,
            xpixel: 0,
            ypixel: 0,
        }
    }
}

impl Winsize {
    /// The 8-byte form.
    pub fn encode(&self) -> [u8; 8] {
        let mut b = [0u8; 8];
        for (i, v) in [self.rows, self.cols, self.xpixel, self.ypixel]
            .into_iter()
            .enumerate()
        {
            if let Some(d) = b.get_mut(i * 2..i * 2 + 2) {
                d.copy_from_slice(&v.to_le_bytes());
            }
        }
        b
    }

    /// From the 8-byte form.
    pub fn decode(b: &[u8]) -> Option<Winsize> {
        let w = |i: usize| -> Option<u16> {
            Some(u16::from_le_bytes(
                b.get(i * 2..i * 2 + 2)?.try_into().ok()?,
            ))
        };
        Some(Winsize {
            rows: w(0)?,
            cols: w(1)?,
            xpixel: w(2)?,
            ypixel: w(3)?,
        })
    }
}

/// A signal the line discipline raises for the foreground group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Raise {
    /// `^C`
    Int,
    /// `^\`
    Quit,
    /// `^Z`
    Tstp,
}

impl Raise {
    /// The Linux signal number.
    pub fn signal(self) -> u32 {
        match self {
            Raise::Int => 2,
            Raise::Quit => 3,
            Raise::Tstp => 20,
        }
    }
}

/// How much input a read may take now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ready {
    /// This many bytes (0 is end of file in canonical mode).
    Now(usize),
    /// Nothing yet: wait (with the `VTIME` timeout in deciseconds, if
    /// any, after which a read returns what there is, maybe 0).
    Wait {
        /// `VTIME` deciseconds, 0 for none.
        timeout_ds: u8,
    },
}

/// Most bytes a terminal buffers in either direction.
pub const BUFFER: usize = 4096;

/// One terminal: its modes and its queues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tty {
    /// The modes.
    pub termios: Termios,
    /// The window size.
    pub winsize: Winsize,
    /// Finished lines for the program (canonical): each ends with its
    /// newline, or ended by `^D` without one; an empty one is end of file.
    lines: VecDeque<Vec<u8>>,
    /// Bytes for the program (non-canonical).
    ready: VecDeque<u8>,
    /// The line being edited (canonical).
    line: Vec<u8>,
    /// Bytes for the master to read: echo and program output.
    to_master: VecDeque<u8>,
    /// The next input byte is taken literally (`VLNEXT`).
    literal: bool,
}

impl Default for Tty {
    fn default() -> Tty {
        Tty::new()
    }
}

fn ctl_echo(out: &mut VecDeque<u8>, b: u8) {
    if b < 0x20 && b != b'\t' && b != b'\n' {
        out.push_back(b'^');
        out.push_back(b + 0x40);
    } else if b == 0x7F {
        out.push_back(b'^');
        out.push_back(b'?');
    } else {
        out.push_back(b);
    }
}

impl Tty {
    /// A terminal with the default modes and size.
    pub fn new() -> Tty {
        Tty {
            termios: Termios::default(),
            winsize: Winsize::default(),
            lines: VecDeque::new(),
            ready: VecDeque::new(),
            line: Vec::new(),
            to_master: VecDeque::new(),
            literal: false,
        }
    }

    /// Set new modes. Leaving canonical mode makes the line being edited
    /// readable; entering it keeps what is already readable.
    pub fn set_termios(&mut self, t: Termios) {
        let was = self.termios.l(lflag::ICANON);
        let now = t.lflag & lflag::ICANON != 0;
        if was && !now {
            for l in self.lines.drain(..) {
                self.ready.extend(l);
            }
            self.ready.extend(self.line.drain(..));
        } else if !was && now && !self.ready.is_empty() {
            self.lines.push_back(self.ready.drain(..).collect());
        }
        self.termios = t;
    }

    /// Throw away pending input (`TCIFLUSH`, and the `NOFLSH`-less signal
    /// characters).
    pub fn flush_input(&mut self) {
        self.lines.clear();
        self.ready.clear();
        self.line.clear();
    }

    /// Throw away output the master has not read (`TCOFLUSH`).
    pub fn flush_output(&mut self) {
        self.to_master.clear();
    }

    /// Room for more input from the master.
    pub fn input_room(&self) -> usize {
        BUFFER.saturating_sub(self.slave_pending() + self.line.len())
    }

    fn echo(&mut self, b: u8) {
        let t = &self.termios;
        if t.l(lflag::ECHO) {
            if t.l(lflag::ECHOCTL) && (b < 0x20 && b != b'\t' && b != b'\n' || b == 0x7F) {
                ctl_echo(&mut self.to_master, b);
            } else {
                self.out_byte(b);
            }
        } else if b == b'\n' && t.l(lflag::ECHONL) && t.l(lflag::ICANON) {
            self.out_byte(b);
        }
    }

    /// Erase the last character of the line (and its echo).
    fn erase_one(&mut self) -> bool {
        // A UTF-8 character is erased whole.
        let Some(&last) = self.line.last() else {
            return false;
        };
        let mut n = 1;
        if last >= 0x80 {
            while n < self.line.len()
                && self
                    .line
                    .get(self.line.len() - n)
                    .is_some_and(|c| c & 0xC0 == 0x80)
            {
                n += 1;
            }
        }
        let ctl = (last < 0x20 && last != b'\t') || last == 0x7F;
        self.line.truncate(self.line.len() - n);
        if self.termios.l(lflag::ECHO) && self.termios.l(lflag::ECHOE) {
            let w = if ctl && self.termios.l(lflag::ECHOCTL) {
                2
            } else {
                1
            };
            for _ in 0..w {
                self.to_master.extend(b"\x08 \x08");
            }
        }
        true
    }

    /// Feed bytes typed at the master. Returns the signals to raise, in
    /// order; bytes that don't fit are dropped (see [`Tty::input_room`]).
    pub fn input(&mut self, bytes: &[u8]) -> Vec<Raise> {
        let mut raised = Vec::new();
        for &raw in bytes {
            let t = self.termios;
            let mut b = raw;
            if t.iflag & iflag::ISTRIP != 0 {
                b &= 0x7F;
            }
            if self.literal {
                self.literal = false;
                self.take(b);
                continue;
            }
            if b == b'\r' {
                if t.iflag & iflag::IGNCR != 0 {
                    continue;
                }
                if t.iflag & iflag::ICRNL != 0 {
                    b = b'\n';
                }
            } else if b == b'\n' && t.iflag & iflag::INLCR != 0 {
                b = b'\r';
            }
            let is = |i: usize| t.cc.get(i).is_some_and(|&c| c != 0 && c == b);
            if t.l(lflag::ISIG) {
                let r = if is(cc::VINTR) {
                    Some(Raise::Int)
                } else if is(cc::VQUIT) {
                    Some(Raise::Quit)
                } else if is(cc::VSUSP) {
                    Some(Raise::Tstp)
                } else {
                    None
                };
                if let Some(r) = r {
                    if !t.l(lflag::NOFLSH) {
                        self.flush_input();
                    }
                    if t.l(lflag::ECHO) {
                        ctl_echo(&mut self.to_master, b);
                    }
                    raised.push(r);
                    continue;
                }
            }
            if t.l(lflag::ICANON) {
                if t.l(lflag::IEXTEN) && is(cc::VLNEXT) {
                    self.literal = true;
                    continue;
                }
                if is(cc::VERASE) {
                    self.erase_one();
                    continue;
                }
                if is(cc::VWERASE) && t.l(lflag::IEXTEN) {
                    while self.line.last().is_some_and(|c| *c == b' ' || *c == b'\t') {
                        self.erase_one();
                    }
                    while self.line.last().is_some_and(|c| *c != b' ' && *c != b'\t') {
                        self.erase_one();
                    }
                    continue;
                }
                if is(cc::VKILL) {
                    if t.l(lflag::ECHOK) && !t.l(lflag::ECHOKE) && t.l(lflag::ECHO) {
                        self.line.clear();
                        self.to_master.extend(b"^U\n");
                    } else {
                        while self.erase_one() {}
                    }
                    continue;
                }
                if is(cc::VEOF) {
                    // The line so far becomes readable, with no newline;
                    // on an empty line it reads as end of file.
                    self.lines.push_back(core::mem::take(&mut self.line));
                    continue;
                }
            }
            self.take(b);
        }
        raised
    }

    fn take(&mut self, b: u8) {
        if self.input_room() == 0 {
            return;
        }
        self.echo(b);
        if self.termios.l(lflag::ICANON) {
            self.line.push(b);
            let t = &self.termios;
            if b == b'\n'
                || (t.cc[cc::VEOL] != 0 && b == t.cc[cc::VEOL])
                || (t.cc[cc::VEOL2] != 0 && b == t.cc[cc::VEOL2])
            {
                self.lines.push_back(core::mem::take(&mut self.line));
            }
        } else {
            self.ready.push_back(b);
        }
    }

    /// How much a read of up to `want` bytes may take now.
    pub fn read_ready(&self, want: usize) -> Ready {
        if self.termios.l(lflag::ICANON) {
            match self.lines.front() {
                Some(l) => Ready::Now(l.len().min(want)),
                None => Ready::Wait { timeout_ds: 0 },
            }
        } else {
            let min = usize::from(self.termios.cc[cc::VMIN]);
            let time = self.termios.cc[cc::VTIME];
            let have = self.ready.len();
            if have >= min.max(1).min(want) || (min == 0 && time == 0) {
                Ready::Now(have.min(want))
            } else {
                Ready::Wait { timeout_ds: time }
            }
        }
    }

    /// Whether a read would not block (for `poll`).
    pub fn readable(&self) -> bool {
        matches!(self.read_ready(1), Ready::Now(_))
    }

    /// Take up to `n` input bytes for the program. A canonical read takes
    /// from one line only (an empty line, end of file, is used up by a
    /// read that returns 0).
    pub fn read(&mut self, n: usize) -> Vec<u8> {
        if self.termios.l(lflag::ICANON) {
            let Some(front) = self.lines.front_mut() else {
                return Vec::new();
            };
            let k = n.min(front.len());
            let out: Vec<u8> = front.drain(..k).collect();
            if front.is_empty() {
                self.lines.pop_front();
            }
            out
        } else {
            let k = n.min(self.ready.len());
            self.ready.drain(..k).collect()
        }
    }

    fn out_byte(&mut self, b: u8) {
        let o = self.termios.oflag;
        if o & oflag::OPOST != 0 {
            if b == b'\n' && o & oflag::ONLCR != 0 {
                self.to_master.extend(b"\r\n");
                return;
            }
            if b == b'\r' && o & oflag::OCRNL != 0 {
                self.to_master.push_back(b'\n');
                return;
            }
        }
        self.to_master.push_back(b);
    }

    /// Room for program output.
    pub fn output_room(&self) -> usize {
        BUFFER.saturating_sub(self.to_master.len())
    }

    /// Program output (as much as there is room for; returns how much was
    /// taken).
    pub fn output(&mut self, bytes: &[u8]) -> usize {
        let mut n = 0;
        for &b in bytes {
            if self.output_room() < 2 {
                break;
            }
            self.out_byte(b);
            n += 1;
        }
        n
    }

    /// Bytes waiting for the master.
    pub fn master_pending(&self) -> usize {
        self.to_master.len()
    }

    /// Bytes waiting for the program (`FIONREAD` on the slave).
    pub fn slave_pending(&self) -> usize {
        self.ready.len() + self.lines.iter().map(Vec::len).sum::<usize>()
    }

    /// Take up to `n` bytes for the master.
    pub fn master_read(&mut self, n: usize) -> Vec<u8> {
        let n = n.min(self.to_master.len());
        self.to_master.drain(..n).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
