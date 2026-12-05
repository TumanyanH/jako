// SPDX-License-Identifier: GPL-2.0-only
//! `cargo xtask spdx-check`: every source file starts with an allowed SPDX header.

use std::fs;
use std::path::{Path, PathBuf};

const TAG: &str = "SPDX-License-Identifier:";
const KERNEL_LICENSE: &str = "GPL-2.0-only";
const PERMISSIVE_LICENSE: &str = "MIT OR Apache-2.0";

/// Paths (relative to the root, `/`-separated) whose files are `MIT OR Apache-2.0` (ADR-0003).
const PERMISSIVE_PATHS: &[&str] = &[
    "crates/jako-abi/",
    "crates/jako-intent-api/",
    "crates/jako-theme/",
    "crates/jako-ui/",
    "crates/jako-settings/",
    "assets/",
    "user/jako-rt/",
    "apps/",
    "docs/INTENT_API.md",
    "docs/SYSCALLS.md",
];

/// Directories that are never scanned.
const SKIP_DIRS: &[&str] = &[".git", "target", "build", "LICENSES", "graphify-out"];

/// Files that are license texts or generated, not sources.
const EXEMPT_FILES: &[&str] = &[
    "LICENSE",
    "COPYING",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "Cargo.lock",
];

const CHECKED_EXTENSIONS: &[&str] = &[
    "rs", "s", "toml", "md", "ld", "sh", "py", "yml", "yaml", "conf",
];

pub fn check(root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    collect(root, &mut files).map_err(|e| format!("scanning {}: {e}", root.display()))?;
    files.sort();

    let mut problems = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let first = fs::read_to_string(path)
            .map_err(|e| format!("{rel}: {e}"))?
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        let Some(at) = first.find(TAG) else {
            problems.push(format!("{rel}: first line has no `{TAG}` header"));
            continue;
        };
        let id = first[at + TAG.len()..]
            .trim()
            .trim_end_matches("-->")
            .trim_end_matches("*/")
            .trim();
        let expected = if PERMISSIVE_PATHS.iter().any(|p| rel.starts_with(p)) {
            PERMISSIVE_LICENSE
        } else {
            KERNEL_LICENSE
        };
        if id != expected {
            problems.push(format!(
                "{rel}: license `{id}`, expected `{expected}` for this path"
            ));
        }
    }

    if problems.is_empty() {
        println!("spdx-check: {} files OK", files.len());
        Ok(())
    } else {
        for p in &problems {
            eprintln!("spdx-check: {p}");
        }
        Err(format!(
            "{} file(s) with missing or wrong SPDX headers",
            problems.len()
        ))
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                collect(&path, out)?;
            }
            continue;
        }
        if EXEMPT_FILES.contains(&name.as_str()) {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if CHECKED_EXTENSIONS.contains(&ext) || name == ".gitignore" {
            out.push(path);
        }
    }
    Ok(())
}
