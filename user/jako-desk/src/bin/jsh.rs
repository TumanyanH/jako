// SPDX-License-Identifier: GPL-2.0-only
//! `jsh`: a small shell in a window (M8c).
//!
//! Built-in commands:
//! - `echo TEXT`: show TEXT, and print it to the console (the serial line):
//!   an effect that leaves the machine, so undo lists it as not undone;
//! - `note TEXT`: append a line to the session's `/tmp/note.txt` (the
//!   notepad's file);
//! - `ls [PATH]`, `cd PATH`, `pwd`, `cat PATH`: browse the namespace (M10):
//!   `/os`, `/cfg`, `/data`, `/scratch`; paths are relative to the working
//!   directory, which starts at `/`;
//! - `cfg diff`: what the configuration layer changes in `/etc`;
//! - `clear`;
//! - `exit` (or the Escape key): close the window and end the process
//!   (undo brings it back).
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{DirEntryHeader, Errno, handles, keys, open_flags};
use jako_desk::Client;
use jako_rt::{println, sys};

jako_rt::entry!(main);

/// Lines of history kept.
const HISTORY: usize = 200;

struct Shell {
    lines: Vec<String>,
    input: String,
    /// The working directory, absolute and normalized.
    cwd: String,
}

/// `path` made absolute against `cwd`, with `.` and `..` resolved by name
/// (the kernel walk resolves symbolic links when it is opened).
fn absolute(cwd: &str, path: &str) -> String {
    let mut parts: Vec<&str> = if path.starts_with('/') {
        Vec::new()
    } else {
        cwd.split('/').filter(|c| !c.is_empty()).collect()
    };
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let mut out = String::new();
    for p in parts {
        out.push('/');
        out.push_str(p);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

impl Shell {
    fn say(&mut self, s: &str) {
        for line in s.split('\n') {
            self.lines.push(String::from(line));
        }
        let extra = self.lines.len().saturating_sub(HISTORY);
        self.lines.drain(..extra);
    }

    fn screen(&self) -> String {
        let mut s = String::new();
        for l in &self.lines {
            s.push_str(l);
            s.push('\n');
        }
        s.push_str("> ");
        s.push_str(&self.input);
        s.push('_');
        s
    }

    /// Run a command line. Returns false for `exit`.
    fn run(&mut self, line: &str) -> bool {
        let (cmd, arg) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        match cmd {
            "" => {}
            "echo" => {
                println!("jsh: {arg}");
                self.say(arg);
            }
            "note" => match append_note(arg) {
                Ok(()) => self.say("noted"),
                Err(e) => self.say(&alloc::format!("note: {e:?}")),
            },
            "ls" => match list(&absolute(&self.cwd, arg)) {
                Ok(names) => self.say(&names),
                Err(e) => self.say(&alloc::format!("ls: {e:?}")),
            },
            "cd" => {
                let to = absolute(&self.cwd, if arg.is_empty() { "/" } else { arg });
                match sys::open(handles::ROOT, &to, open_flags::DIRECTORY) {
                    Ok(h) => {
                        let _ = sys::close(h);
                        self.cwd = to;
                    }
                    Err(e) => self.say(&alloc::format!("cd: {e:?}")),
                }
            }
            "pwd" => {
                let cwd = self.cwd.clone();
                self.say(&cwd);
            }
            "cat" => match read(&absolute(&self.cwd, arg)) {
                Ok(text) => self.say(&text),
                Err(e) => self.say(&alloc::format!("cat: {e:?}")),
            },
            "cfg" if arg.trim() == "diff" => match cfg_diff() {
                Ok(t) if t.is_empty() => self.say("no changes"),
                Ok(t) => self.say(t.trim_end()),
                Err(e) => self.say(&alloc::format!("cfg: {e:?}")),
            },
            "install" => {
                let a: Vec<&str> = arg.split_whitespace().collect();
                let text = match a.as_slice() {
                    [] => installer(0, 0).map(|t| {
                        t + "install N yes: erase disk N and install Jako on it"
                    }),
                    [n, "yes"] => match n.parse::<u64>() {
                        Ok(n) => installer(1, n),
                        Err(_) => Ok(String::from("install N yes")),
                    },
                    _ => Ok(String::from(
                        "install: list disks; install N yes: erase disk N and install",
                    )),
                };
                match text {
                    Ok(t) => self.say(t.trim_end()),
                    Err(e) => self.say(&alloc::format!("install: {e:?}")),
                }
            }
            "clear" => self.lines.clear(),
            "exit" => return false,
            "help" => self.say(
                "echo TEXT | note TEXT | ls [PATH] | cd PATH | pwd | cat PATH | cfg diff | install | clear | exit",
            ),
            other => self.say(&alloc::format!("{other}: no such command")),
        }
        true
    }
}

/// The installer's text (`sys::install`).
fn installer(op: u64, disk: u64) -> Result<String, Errno> {
    let mut buf = alloc::vec![0u8; 4096];
    let n = sys::install(op, disk, &mut buf)?.min(buf.len());
    buf.truncate(n);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn append_note(text: &str) -> Result<(), Errno> {
    let h = sys::open(
        handles::TMP,
        "note.txt",
        open_flags::WRITE | open_flags::CREATE,
    )?;
    let end = sys::fstat(h)?.size;
    sys::seek(h, end as i64, 0)?;
    let mut line = String::from(text);
    line.push('\n');
    let r = sys::write(h, line.as_bytes()).map(|_| ());
    let _ = sys::close(h);
    r
}

fn list(path: &str) -> Result<String, Errno> {
    let dir = sys::open(handles::ROOT, path, open_flags::DIRECTORY)?;
    let mut out = String::new();
    let mut buf = [0u8; DirEntryHeader::SIZE + 256];
    let mut i = 0;
    let r = loop {
        match sys::readdir(dir, i, &mut buf) {
            Ok(Some((hdr, name))) => {
                out.push_str(name);
                if hdr.kind == jako_abi::FileKind::Directory {
                    out.push('/');
                }
                out.push_str("  ");
                i += 1;
            }
            Ok(None) => break Ok(out),
            Err(e) => break Err(e),
        }
    };
    let _ = sys::close(dir);
    r
}

fn cfg_diff() -> Result<String, Errno> {
    let mut buf = vec![0u8; 8192];
    let n = sys::cfg_diff(handles::ROOT, &mut buf)?;
    buf.truncate(n);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read(path: &str) -> Result<String, Errno> {
    let h = sys::open(handles::ROOT, path, 0)?;
    let mut data = Vec::new();
    let mut buf = vec![0u8; 4096];
    loop {
        match sys::read(h, &mut buf)? {
            0 => break,
            n => data.extend_from_slice(buf.get(..n).unwrap_or(&[])),
        }
    }
    let _ = sys::close(h);
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn run(win: u8) -> Result<(), Errno> {
    let mut c = Client::connect(win, "shell")?;
    let mut sh = Shell {
        lines: vec![String::from("jsh: type help")],
        input: String::new(),
        cwd: String::from("/"),
    };
    c.show(&sh.screen())?;
    loop {
        match c.key()? {
            keys::ENTER => {
                let line = core::mem::take(&mut sh.input);
                sh.say(&alloc::format!("> {line}"));
                if !sh.run(&line) {
                    return c.bye();
                }
            }
            keys::BACKSPACE => {
                sh.input.pop();
            }
            keys::ESCAPE | keys::CLOSE => return c.bye(),
            k if (0x20..0x7F).contains(&k) => sh.input.push(char::from(k as u8)),
            _ => {}
        }
        c.show(&sh.screen())?;
    }
}

fn main() -> u64 {
    let args = jako_rt::args();
    let win = args
        .split_whitespace()
        .nth(1)
        .and_then(|w| w.parse().ok())
        .unwrap_or(1);
    match run(win) {
        Ok(()) => 0,
        Err(e) => {
            println!("jsh: {e:?}");
            1
        }
    }
}
