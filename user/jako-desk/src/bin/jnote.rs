// SPDX-License-Identifier: GPL-2.0-only
//! `jnote`: a notepad for `/tmp/note.txt` (M8c, M8b).
//!
//! Every key edits the text and saves the whole file at once, so the file
//! on the tmpfs always matches the window. Undo takes the file back with
//! the window (M8b: the tmpfs is checkpointed with the processes).
//! Before each edit it reads the file again, so lines the shell's `note`
//! command appended show up too.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{Errno, handles, keys, open_flags};
use jako_desk::Client;
use jako_rt::{println, sys};
use jako_ui::Node;

jako_rt::entry!(main);

const FILE: &str = "note.txt";

fn load() -> Result<String, Errno> {
    let h = match sys::open(handles::TMP, FILE, 0) {
        Ok(h) => h,
        Err(Errno::NoEnt) => return Ok(String::new()),
        Err(e) => return Err(e),
    };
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

fn save(text: &str) -> Result<(), Errno> {
    let h = sys::open(
        handles::TMP,
        FILE,
        open_flags::WRITE | open_flags::CREATE | open_flags::TRUNCATE,
    )?;
    let r = sys::write(h, text.as_bytes()).map(|_| ());
    let _ = sys::close(h);
    r
}

fn view(text: &str) -> String {
    let mut s = String::from(text);
    s.push('_');
    s
}

/// The Clear button's id.
const CLEAR: u16 = 1;

/// The window (U3): a toolbar with the length and a Clear button, above
/// the note.
fn tree(text: &str) -> Node {
    Node::Column(vec![
        Node::Row(vec![
            Node::Text(alloc::format!("{} characters", text.chars().count())),
            Node::Spacer,
            Node::Button {
                id: CLEAR,
                label: String::from("Clear"),
            },
        ]),
        Node::Mono(view(text)),
    ])
}

fn run(win: u8) -> Result<(), Errno> {
    let mut c = Client::connect(win, "note.txt")?;
    c.show_ui(&tree(&load()?))?;
    loop {
        let key = c.key()?;
        let mut text = load()?;
        if key == keys::CLOSE {
            return c.bye();
        }
        if jako_ui::clicked(key) == Some(CLEAR) {
            text.clear();
            save(&text)?;
            c.show_ui(&tree(&text))?;
            continue;
        }
        match key {
            keys::ENTER => text.push('\n'),
            keys::BACKSPACE => {
                text.pop();
            }
            k if (0x20..0x7F).contains(&k) => text.push(char::from(k as u8)),
            _ => {
                c.show_ui(&tree(&text))?;
                continue;
            }
        }
        save(&text)?;
        c.show_ui(&tree(&text))?;
    }
}

fn main() -> u64 {
    let args = jako_rt::args();
    let win = args
        .split_whitespace()
        .nth(1)
        .and_then(|w| w.parse().ok())
        .unwrap_or(2);
    match run(win) {
        Ok(()) => 0,
        Err(e) => {
            println!("jnote: {e:?}");
            1
        }
    }
}
