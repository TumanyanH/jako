// SPDX-License-Identifier: MIT OR Apache-2.0
//! jdocs: the M7 workload, a small notes browser.
//!
//! - **App start:** read `/docs/jdocs.conf`, list `/docs/notes`, open the
//!   most recently used note, parse its markdown, and render it into a
//!   text buffer of `cols` columns.
//! - **Each key** (Jako's scripted keyboard, `jako::input_read`): the code
//!   is the index of a link in the current note. Open that note and render
//!   it.
//! - After each render, `jako::mark(0, checksum)` tells the kernel the step
//!   is on screen. The checksum (FNV-1a of the rendered text) lets a run
//!   with speculation on be compared with one with it off.
//!
//! Nothing is printed until the session ends, so console output does not
//! distort the measured steps. At the end, one line per step: the note
//! and the checksum.
//!
//! Outside Jako (no `jako` imports) it renders the start note and exits.

use std::fmt::Write as _;
use std::io::Write as _;

mod jako {
    #[link(wasm_import_module = "jako")]
    unsafe extern "C" {
        #[link_name = "input_read"]
        fn raw_input_read() -> i32;
        #[link_name = "mark"]
        fn raw_mark(kind: i32, value: i64) -> i32;
    }

    /// The next key's code, or `None` when the session is over.
    pub fn input_read() -> Option<u16> {
        // SAFETY: a host import with no arguments and no memory access.
        let k = unsafe { raw_input_read() };
        u16::try_from(k).ok()
    }

    /// Mark the current step as rendered.
    pub fn mark(checksum: u64) {
        // SAFETY: a host import that takes two integers.
        let _ = unsafe { raw_mark(0, checksum as i64) };
    }
}

const ROOT: &str = "/docs";

struct Config {
    mru: String,
    cols: usize,
}

fn config() -> Result<Config, String> {
    let text = std::fs::read_to_string(format!("{ROOT}/jdocs.conf"))
        .map_err(|e| format!("jdocs.conf: {e}"))?;
    let mut mru = None;
    let mut cols = 80;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "mru" => mru = Some(v.trim().to_string()),
                "cols" => cols = v.trim().parse().unwrap_or(80),
                _ => {}
            }
        }
    }
    Ok(Config {
        mru: mru.ok_or("jdocs.conf: no mru")?,
        cols: cols.clamp(20, 200),
    })
}

/// A rendered note: the text buffer and the link targets in order.
struct Page {
    text: String,
    links: Vec<String>,
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Inline markdown: `[text](target)` becomes `text[n]`, `**`/`*`/`` ` ``
/// markers are dropped. Link targets are collected in order.
fn inline(src: &str, links: &mut Vec<String>, out: &mut String) {
    let mut rest = src;
    while let Some(i) = rest.find(['[', '*', '`']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with('[')
            && let Some(close) = tail.find("](")
            && let Some(end) = tail[close + 2..].find(')')
        {
            let text = &tail[1..close];
            let target = &tail[close + 2..close + 2 + end];
            links.push(target.to_string());
            let _ = write!(out, "{text}[{}]", links.len());
            rest = &tail[close + 3 + end..];
            continue;
        }
        // A lone marker: skip it.
        rest = &tail[1..];
        if tail.starts_with('[') {
            out.push('[');
        }
    }
    out.push_str(rest);
}

/// Append `text` to `out`, word-wrapped at `cols`, each line prefixed.
fn wrap(text: &str, cols: usize, first: &str, next: &str, out: &mut String) {
    let mut line = String::from(first);
    let mut empty = true;
    for word in text.split_whitespace() {
        if !empty && line.len() + 1 + word.len() > cols {
            out.push_str(&line);
            out.push('\n');
            line = String::from(next);
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(word);
        empty = false;
    }
    if !empty {
        out.push_str(&line);
        out.push('\n');
    }
}

fn render(markdown: &str, cols: usize) -> Page {
    let mut text = String::with_capacity(markdown.len() + markdown.len() / 8);
    let mut links = Vec::new();
    let mut para = String::new();
    let mut in_code = false;
    let flush = |para: &mut String, text: &mut String, links: &mut Vec<String>| {
        if !para.is_empty() {
            let mut s = String::new();
            inline(para, links, &mut s);
            wrap(&s, cols, "", "", text);
            text.push('\n');
            para.clear();
        }
    };
    for line in markdown.lines() {
        if line.starts_with("```") {
            flush(&mut para, &mut text, &mut links);
            in_code = !in_code;
            continue;
        }
        if in_code {
            text.push_str("    ");
            text.push_str(line);
            text.push('\n');
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut para, &mut text, &mut links);
        } else if let Some(h) = trimmed.strip_prefix('#') {
            flush(&mut para, &mut text, &mut links);
            let level = 1 + h.chars().take_while(|&c| c == '#').count();
            let title = h.trim_start_matches('#').trim();
            let mut s = String::new();
            inline(title, &mut links, &mut s);
            let upper = if level == 1 { s.to_uppercase() } else { s };
            text.push_str(&upper);
            text.push('\n');
            let rule = if level == 1 { '=' } else { '-' };
            text.extend(std::iter::repeat_n(rule, upper.chars().count().min(cols)));
            text.push_str("\n\n");
        } else if let Some(item) = trimmed.strip_prefix("- ") {
            flush(&mut para, &mut text, &mut links);
            let mut s = String::new();
            inline(item, &mut links, &mut s);
            wrap(&s, cols, "  * ", "    ", &mut text);
        } else {
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(trimmed);
        }
    }
    flush(&mut para, &mut text, &mut links);
    Page { text, links }
}

fn open(path: &str, cols: usize) -> Result<Page, String> {
    let bytes = std::fs::read(format!("{ROOT}/{path}")).map_err(|e| format!("{path}: {e}"))?;
    Ok(render(&String::from_utf8_lossy(&bytes), cols))
}

fn main() {
    let mut log = String::new();
    let result = (|| -> Result<(), String> {
        let cfg = config()?;
        let notes = std::fs::read_dir(format!("{ROOT}/notes"))
            .map_err(|e| format!("notes/: {e}"))?
            .count();
        let mut path = cfg.mru.clone();
        let mut page = open(&path, cfg.cols)?;
        let sum = fnv(page.text.as_bytes());
        jako::mark(sum);
        let _ = writeln!(log, "jdocs: {notes} notes, start {path} {sum:016x}");
        let mut step = 0;
        while let Some(code) = jako::input_read() {
            step += 1;
            if page.links.is_empty() {
                return Err(format!("{path}: no links to follow"));
            }
            let target = &page.links[usize::from(code) % page.links.len()];
            path = format!("notes/{target}");
            page = open(&path, cfg.cols)?;
            let sum = fnv(page.text.as_bytes());
            jako::mark(sum);
            let _ = writeln!(log, "jdocs: step {step} key {code} {path} {sum:016x}");
        }
        Ok(())
    })();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(log.as_bytes());
    if let Err(e) = &result {
        let _ = writeln!(out, "jdocs: error: {e}");
    }
    let _ = out.flush();
    std::process::exit(i32::from(result.is_err()));
}
