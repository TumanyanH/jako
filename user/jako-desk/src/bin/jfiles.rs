// SPDX-License-Identifier: GPL-2.0-only
//! `jfiles`: the Files app (U4, ADR-0047), started with F5.
//!
//! It browses the user's domain, `/data` (persistent, M11), starting in
//! `/data/workspaces`:
//! - a *workspace* is a folder there; "New workspace" makes the next
//!   `workspace-N`;
//! - inside a workspace, "Snapshot" copies it whole to
//!   `/data/snapshots/<workspace>/NNNN`, and "Restore" puts the latest
//!   snapshot back (everything in the workspace is replaced by it);
//! - entries are buttons: a folder opens, "Up" goes back (never above
//!   `/data`).
//!
//! Keys do what the buttons do: `1`..`9` open an entry, `u` up, `w` new
//! workspace, `s` snapshot, `r` restore.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{Errno, keys};
use jako_desk::Client;
use jako_rt::println;
use jako_ui::Node;

jako_rt::entry!(main);

const TOP: &str = "/data";
const WORKSPACES: &str = "/data/workspaces";
const SNAPSHOTS: &str = "/data/snapshots";

const UP: u16 = 1;
const NEW: u16 = 2;
const SNAPSHOT: u16 = 3;
const RESTORE: u16 = 4;
const ENTRY: u16 = 100;

struct Files {
    path: String,
    entries: Vec<(String, bool)>,
    status: String,
}

/// The workspace `path` is in (its name), if any.
fn workspace_of(path: &str) -> Option<&str> {
    path.strip_prefix(WORKSPACES)?
        .strip_prefix('/')?
        .split('/')
        .next()
        .filter(|w| !w.is_empty())
}

fn snapshots_of(ws: &str) -> Vec<u32> {
    let names = jako_desk::list_dir(&alloc::format!("{SNAPSHOTS}/{ws}")).unwrap_or_default();
    jako_settings::versions(names.iter().map(|(n, _)| n.as_str()))
}

impl Files {
    fn reload(&mut self) {
        self.entries = jako_desk::list_dir(&self.path).unwrap_or_default();
    }

    fn open(&mut self, i: usize) -> Result<String, Errno> {
        let (name, dir) = self.entries.get(i).cloned().ok_or(Errno::NoEnt)?;
        if !dir {
            let size = jako_rt::sys::stat(
                jako_abi::handles::ROOT,
                &alloc::format!("{}/{name}", self.path),
            )
            .map(|s| s.size)
            .unwrap_or(0);
            return Ok(alloc::format!("{name}: {size} bytes"));
        }
        self.path = alloc::format!("{}/{name}", self.path);
        self.reload();
        Ok(String::new())
    }

    fn up(&mut self) -> Result<String, Errno> {
        if self.path == TOP {
            return Ok(String::from("This is the top of /data"));
        }
        if let Some(i) = self.path.rfind('/') {
            self.path.truncate(i.max(1));
        }
        self.reload();
        Ok(String::new())
    }

    fn new_workspace(&mut self) -> Result<String, Errno> {
        let have = jako_desk::list_dir(WORKSPACES).unwrap_or_default();
        let n = (1..)
            .find(|n| {
                let name = alloc::format!("workspace-{n}");
                !have.iter().any(|(h, _)| *h == name)
            })
            .unwrap_or(1);
        let name = alloc::format!("workspace-{n}");
        jako_desk::make_dirs(&alloc::format!("{WORKSPACES}/{name}"))?;
        self.reload();
        Ok(alloc::format!("Made {name}"))
    }

    fn snapshot(&mut self) -> Result<String, Errno> {
        let ws = String::from(workspace_of(&self.path).ok_or(Errno::Inval)?);
        let n = snapshots_of(&ws).last().map_or(1, |v| v + 1);
        let to = alloc::format!("{SNAPSHOTS}/{ws}/{}", jako_settings::version_name(n));
        jako_desk::copy_tree(&alloc::format!("{WORKSPACES}/{ws}"), &to)?;
        Ok(alloc::format!("Snapshot {n} of {ws} taken"))
    }

    fn restore(&mut self) -> Result<String, Errno> {
        let ws = String::from(workspace_of(&self.path).ok_or(Errno::Inval)?);
        let n = *snapshots_of(&ws).last().ok_or(Errno::NoEnt)?;
        let from = alloc::format!("{SNAPSHOTS}/{ws}/{}", jako_settings::version_name(n));
        let root = alloc::format!("{WORKSPACES}/{ws}");
        jako_desk::clear_dir(&root)?;
        jako_desk::copy_tree(&from, &root)?;
        // The folder shown may be gone now.
        if jako_desk::list_dir(&self.path).is_err() {
            self.path = root;
        }
        self.reload();
        Ok(alloc::format!("{ws} restored from snapshot {n}"))
    }

    fn tree(&self) -> Node {
        let mut rows = vec![Node::Row(vec![
            Node::Button {
                id: UP,
                label: String::from("Up"),
            },
            Node::Text(self.path.clone()),
            Node::Spacer,
            Node::Button {
                id: NEW,
                label: String::from("New workspace"),
            },
        ])];
        if let Some(ws) = workspace_of(&self.path) {
            let n = snapshots_of(ws).len();
            rows.push(Node::Row(vec![
                Node::Button {
                    id: SNAPSHOT,
                    label: String::from("Snapshot"),
                },
                Node::Button {
                    id: RESTORE,
                    label: String::from("Restore"),
                },
                Node::Spacer,
            ]));
            rows.push(Node::Text(alloc::format!("{ws}: {n} snapshot(s)")));
        }
        if self.entries.is_empty() {
            rows.push(Node::Text(String::from("(empty)")));
        }
        for (i, (name, dir)) in self.entries.iter().enumerate().take(24) {
            let label = if *dir {
                alloc::format!("{}  {name}/", i + 1)
            } else {
                alloc::format!("{}  {name}", i + 1)
            };
            rows.push(Node::Button {
                id: ENTRY + i as u16,
                label,
            });
        }
        rows.push(Node::Text(String::from(
            "Keys: 1-9 open, u up,\nw new workspace,\ns snapshot, r restore",
        )));
        rows.push(Node::Text(self.status.clone()));
        Node::Column(rows)
    }

    fn act(&mut self, code: u16) -> Option<Result<String, Errno>> {
        let id = match jako_ui::clicked(code) {
            Some(id) => id,
            None => match code {
                k @ 0x31..=0x39 => ENTRY + (k - 0x31),
                0x75 => UP,
                0x77 => NEW,
                0x73 => SNAPSHOT,
                0x72 => RESTORE,
                _ => return None,
            },
        };
        Some(match id {
            UP => self.up(),
            NEW => self.new_workspace(),
            SNAPSHOT => self.snapshot(),
            RESTORE => self.restore(),
            id if id >= ENTRY => self.open(usize::from(id - ENTRY)),
            _ => return None,
        })
    }
}

fn run(win: u8) -> Result<(), Errno> {
    let mut c = Client::connect(win, "Files")?;
    jako_desk::make_dirs(WORKSPACES)?;
    let mut f = Files {
        path: String::from(WORKSPACES),
        entries: Vec::new(),
        status: String::new(),
    };
    f.reload();
    c.show_ui(&f.tree())?;
    loop {
        let key = c.key()?;
        if key == keys::CLOSE {
            return c.bye();
        }
        f.status = match f.act(key) {
            None => continue,
            Some(Ok(s)) => s,
            Some(Err(e)) => alloc::format!("Could not: {e:?}"),
        };
        c.show_ui(&f.tree())?;
    }
}

fn main() -> u64 {
    let args = jako_rt::args();
    let win = args
        .split_whitespace()
        .nth(1)
        .and_then(|w| w.parse().ok())
        .unwrap_or(3);
    match run(win) {
        Ok(()) => 0,
        Err(e) => {
            println!("jfiles: {e:?}");
            1
        }
    }
}
