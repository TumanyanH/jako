// SPDX-License-Identifier: GPL-2.0-only
//! `jsettings`: the Settings app (U4, ADR-0047), started with F6.
//!
//! It is a view of `/etc/jako/desktop.conf` (natively
//! `/cfg/system/etc/jako/desktop.conf`, over the default in
//! `/os/defaults/etc`):
//! - every setting shows its value and its default, and buttons for its
//!   values;
//! - "Changes" is `cfg diff`: everything the configuration layer changes
//!   in `/etc`;
//! - every change first keeps the file as it was as a numbered version
//!   (`/cfg/system/history/jako_desktop.conf/NNNN`); any version can be
//!   restored, which is a change too, so nothing is ever lost;
//! - "Defaults" removes the file, so the defaults apply again.
//!
//! - "This computer" is the hardware report (M13a): CPU, memory,
//!   firmware, ACPI, disks and USB devices.
//!
//! After a change it tells the compositor, which applies the theme and the
//! clock at once. Keys do what the buttons do: `1`..`9` pick a theme, `c`
//! switches the clock, `r` restores the latest version, `d` resets.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{Errno, handles, keys};
use jako_desk::Client;
use jako_rt::{println, sys};
use jako_settings::{self as settings, DESKTOP, DESKTOP_FILE, Kind};
use jako_ui::Node;

jako_rt::entry!(main);

const CFG: &str = "/cfg/system/etc";
const DEFAULTS: &str = "/os/defaults/etc";

/// Button ids: a value of setting `s` is `VALUE + s * 32 + i`; version
/// `n` is `VERSION + n`.
const RESET: u16 = 1;
const RESTORE_LATEST: u16 = 2;
const VALUE: u16 = 64;
const VERSION: u16 = 1024;

fn path() -> String {
    alloc::format!("{CFG}/{DESKTOP_FILE}")
}

fn history() -> String {
    alloc::format!("/cfg/system/{}", settings::history_of(DESKTOP_FILE))
}

fn text_of(p: &str) -> Option<String> {
    jako_desk::read_file(p)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The file as the configuration layer has it (None: the defaults apply).
fn current() -> Option<String> {
    text_of(&path())
}

fn default_text() -> String {
    text_of(&alloc::format!("{DEFAULTS}/{DESKTOP_FILE}")).unwrap_or_default()
}

fn versions() -> Vec<u32> {
    let names = jako_desk::list_dir(&history()).unwrap_or_default();
    settings::versions(names.iter().map(|(n, _)| n.as_str()))
}

/// The values setting `s` can take.
fn choices(s: &settings::Setting) -> Vec<String> {
    match s.kind {
        Kind::Choice(c) => c.iter().map(|v| String::from(*v)).collect(),
        Kind::Theme => jako_desk::list_dir(jako_theme::THEMES_PATH)
            .unwrap_or_default()
            .into_iter()
            .filter(|(n, dir)| *dir && jako_theme::theme_name_ok(n))
            .map(|(n, _)| n)
            .collect(),
    }
}

/// Keep the file as it is now as the next version. With no file, the
/// version is the defaults' text, so restoring it gives the same values.
fn keep_version() -> Result<(), Errno> {
    let old = current().unwrap_or_else(default_text);
    let next = versions().last().map_or(1, |v| v + 1);
    let dir = history();
    jako_desk::make_dirs(&dir)?;
    jako_desk::write_file(
        &alloc::format!("{dir}/{}", settings::version_name(next)),
        old.as_bytes(),
    )
}

fn save(text: &str) -> Result<(), Errno> {
    keep_version()?;
    jako_desk::make_dirs(&alloc::format!("{CFG}/jako"))?;
    jako_desk::write_file(&path(), text.as_bytes())
}

/// Set `key` to `value`; false if it already had that value.
fn set(key: &str, value: &str) -> Result<bool, Errno> {
    if !settings::value_ok(value) {
        return Err(Errno::Inval);
    }
    let base = current().unwrap_or_else(default_text);
    let s = settings::setting(key).ok_or(Errno::Inval)?;
    if settings::value(Some(&base), s) == value {
        return Ok(false);
    }
    save(&settings::set(&base, key, value))?;
    Ok(true)
}

fn reset() -> Result<(), Errno> {
    if current().is_none() {
        return Ok(());
    }
    keep_version()?;
    sys::unlink(handles::ROOT, &path())
}

fn restore(n: u32) -> Result<(), Errno> {
    let p = alloc::format!("{}/{}", history(), settings::version_name(n));
    let text = text_of(&p).ok_or(Errno::NoEnt)?;
    save(&text)
}

fn computer() -> String {
    let mut buf = vec![0u8; 2048];
    match sys::hw_report(&mut buf) {
        // One screen line each: a long CPU name is cut, not wrapped.
        Ok(n) => String::from_utf8_lossy(buf.get(..n.min(buf.len())).unwrap_or(&[]))
            .lines()
            .map(|l| match l.char_indices().nth(40) {
                Some((i, _)) => alloc::format!("{}...", &l[..i]),
                None => String::from(l),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => alloc::format!("(hardware report: {e:?})"),
    }
}

fn diff() -> String {
    let mut buf = vec![0u8; 4096];
    match sys::cfg_diff(handles::ROOT, &mut buf) {
        Ok(0) => String::from("(none: everything is as the OS image has it)"),
        Ok(n) => String::from_utf8_lossy(buf.get(..n.min(buf.len())).unwrap_or(&[])).into_owned(),
        Err(e) => alloc::format!("(cfg diff: {e:?})"),
    }
}

fn tree(status: &str) -> Node {
    let text = current();
    let mut rows = vec![Node::Text(alloc::format!(
        "Desktop settings: /etc/{DESKTOP_FILE}"
    ))];
    for (si, s) in DESKTOP.iter().enumerate() {
        let v = settings::value(text.as_deref(), s);
        rows.push(Node::Text(alloc::format!(
            "{}: {v}   (default {})",
            s.label,
            s.default
        )));
        let mut buttons = Vec::new();
        for (i, c) in choices(s).into_iter().enumerate().take(32) {
            let label = if c == v { alloc::format!("[{c}]") } else { c };
            buttons.push(Node::Button {
                id: VALUE + si as u16 * 32 + i as u16,
                label,
            });
        }
        buttons.push(Node::Spacer);
        rows.push(Node::Row(buttons));
    }
    let vs = versions();
    let mut hist = vec![
        Node::Button {
            id: RESET,
            label: String::from("Defaults"),
        },
        Node::Button {
            id: RESTORE_LATEST,
            label: String::from("Restore latest"),
        },
    ];
    for &n in vs.iter().rev().take(6) {
        hist.push(Node::Button {
            id: VERSION + n as u16,
            label: alloc::format!("v{n}"),
        });
    }
    hist.push(Node::Spacer);
    rows.push(Node::Text(alloc::format!("Versions kept: {}", vs.len())));
    rows.push(Node::Row(hist));
    rows.push(Node::Text(String::from(status)));
    rows.push(Node::Text(String::from("This computer:")));
    rows.push(Node::Text(computer()));
    rows.push(Node::Text(String::from("Changes (cfg diff):")));
    rows.push(Node::Mono(diff()));
    Node::Column(rows)
}

/// What a click or key does.
fn act(code: u16) -> Option<Result<String, Errno>> {
    let theme = DESKTOP.iter().position(|s| s.key == "theme")?;
    let clock = DESKTOP.iter().position(|s| s.key == "clock")?;
    let pick = |si: usize, i: usize| -> Result<String, Errno> {
        let s = DESKTOP.get(si).ok_or(Errno::Inval)?;
        let v = choices(s).into_iter().nth(i).ok_or(Errno::Inval)?;
        Ok(if set(s.key, &v)? {
            alloc::format!("{} set to {v}", s.label)
        } else {
            alloc::format!("{} is {v} already", s.label)
        })
    };
    if let Some(id) = jako_ui::clicked(code) {
        return Some(match id {
            RESET => reset().map(|()| String::from("Back to the defaults")),
            RESTORE_LATEST => restore_latest(),
            id if id >= VERSION => {
                let n = u32::from(id - VERSION);
                restore(n).map(|()| alloc::format!("Version {n} restored"))
            }
            id if id >= VALUE => {
                let k = usize::from(id - VALUE);
                pick(k / 32, k % 32)
            }
            _ => return None,
        });
    }
    Some(match code {
        k @ 0x31..=0x39 => pick(theme, usize::from(k - 0x31)),
        0x63 => {
            let s = DESKTOP.get(clock)?;
            let text = current();
            let now = settings::value(text.as_deref(), s);
            let i = choices(s).iter().position(|c| c == now).unwrap_or(0);
            pick(clock, (i + 1) % choices(s).len().max(1))
        }
        0x72 => restore_latest(),
        0x64 => reset().map(|()| String::from("Back to the defaults")),
        _ => return None,
    })
}

fn restore_latest() -> Result<String, Errno> {
    let n = *versions().last().ok_or(Errno::NoEnt)?;
    restore(n).map(|()| alloc::format!("Version {n} restored"))
}

fn run(win: u8) -> Result<(), Errno> {
    let mut c = Client::connect(win, "Settings")?;
    c.show_ui(&tree(""))?;
    loop {
        let key = c.key()?;
        if key == keys::CLOSE {
            return c.bye();
        }
        let status = match act(key) {
            None => continue,
            Some(Ok(s)) => {
                c.settings_changed()?;
                s
            }
            Some(Err(e)) => alloc::format!("Not changed: {e:?}"),
        };
        c.show_ui(&tree(&status))?;
    }
}

fn main() -> u64 {
    let args = jako_rt::args();
    let win = args
        .split_whitespace()
        .nth(1)
        .and_then(|w| w.parse().ok())
        .unwrap_or(4);
    match run(win) {
        Ok(()) => 0,
        Err(e) => {
            println!("jsettings: {e:?}");
            1
        }
    }
}
