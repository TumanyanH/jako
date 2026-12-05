// SPDX-License-Identifier: GPL-2.0-only
//! M9a: the Linux binaries in the initramfs, and the host reference check.
//!
//! The acceptance program is an unmodified static musl busybox: the
//! project's own prebuilt x86_64 binary, pinned by SHA-256 and cached in
//! `build/cache/`. `JAKO_BUSYBOX=/path` uses another build instead (it is
//! not hash-checked), and `JAKO_OFFLINE=1` never downloads.
//!
//! `cargo xtask m9a-reference` runs every case of
//! `initramfs/defaults/etc/m9a/cases.txt` with the same binary on the Linux host and
//! compares the output and exit status byte for byte; `--write` replaces
//! the expectations with what the host produced.

use std::fs;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Result, root};

const BUSYBOX_VERSION: &str = "1.35.0";
const BUSYBOX_URL: &str = "https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox";
const BUSYBOX_SHA256: &str = "6e123e7f3202a8c1e9b1f94d8941580a25135382b99e8d3e34fb858bba311348";
/// Where the cases live, relative to the root.
const CASES: &str = "initramfs/defaults/etc/m9a/cases.txt";

fn sha256(path: &Path) -> Result<String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .next()
        .map(String::from)
        .ok_or_else(|| format!("sha256sum {}: no output", path.display()))
}

fn verified(path: &Path) -> Result<()> {
    let got = sha256(path)?;
    if got == BUSYBOX_SHA256 {
        Ok(())
    } else {
        Err(format!(
            "{}: SHA-256 {got}, expected {BUSYBOX_SHA256}; delete it to download again",
            path.display()
        ))
    }
}

/// The busybox binary for `/bin/busybox`. With `required`, a missing one
/// (offline, download failed) is an error; otherwise a warning and `None`.
pub fn busybox(required: bool) -> Result<Option<PathBuf>> {
    if let Ok(p) = std::env::var("JAKO_BUSYBOX") {
        return Ok(Some(PathBuf::from(p)));
    }
    let cache = root()
        .join("build/cache")
        .join(format!("busybox-{BUSYBOX_VERSION}-x86_64-linux-musl"));
    if cache.exists() {
        verified(&cache)?;
        return Ok(Some(cache));
    }
    let missing = |why: String| {
        let msg = format!(
            "no busybox for the M9a tests ({why}); set JAKO_BUSYBOX=/path/to/static/busybox"
        );
        if required {
            Err(msg)
        } else {
            eprintln!("xtask: warning: {msg}");
            Ok(None)
        }
    };
    if std::env::var_os("JAKO_OFFLINE").is_some() {
        return missing(String::from("JAKO_OFFLINE is set"));
    }
    fs::create_dir_all(root().join("build/cache"))
        .map_err(|e| format!("mkdir build/cache: {e}"))?;
    let partial = cache.with_extension("part");
    println!("xtask: downloading busybox {BUSYBOX_VERSION} from {BUSYBOX_URL}");
    let status = Command::new("curl")
        .args(["-sSfL", "--retry", "2", "-o"])
        .arg(&partial)
        .arg(BUSYBOX_URL)
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => return missing(format!("curl failed with {s}")),
        Err(e) => return missing(format!("cannot run curl: {e}")),
    }
    if let Err(e) = verified(&partial) {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    fs::rename(&partial, &cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    Ok(Some(cache))
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(|e| format!("mkdir {}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", from.display()))?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if src.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).map_err(|e| format!("{}: {e}", src.display()))?;
        }
    }
    Ok(())
}

/// Run one case on the host: output (stdout and stderr in one stream, as
/// on Jako's console) and exit status (128 + N for signal N).
fn run_case(busybox: &Path, dir: &Path, args: &str) -> Result<(Vec<u8>, u64)> {
    let out_path = dir.join(".m9a-out");
    let out = fs::File::create(&out_path).map_err(|e| format!("{}: {e}", out_path.display()))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("{}: {e}", out_path.display()))?;
    let status = Command::new(busybox)
        .arg0("busybox")
        .args(args.split(' ').filter(|a| !a.is_empty()))
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/bin:/sbin")
        .env("HOME", "/")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .status()
        .map_err(|e| format!("cannot run {}: {e}", busybox.display()))?;
    let code = match (status.code(), status.signal()) {
        (Some(c), _) => c as u64,
        (None, Some(s)) => 128 + s as u64,
        _ => 255,
    };
    let bytes = fs::read(&out_path).map_err(|e| format!("{}: {e}", out_path.display()))?;
    fs::remove_file(&out_path).map_err(|e| format!("{}: {e}", out_path.display()))?;
    Ok((bytes, code))
}

/// `cargo xtask m9a-reference [--write]`.
pub fn reference(write: bool) -> Result {
    let busybox = busybox(true)?.ok_or("no busybox")?;
    let cases_path = root().join(CASES);
    let text =
        fs::read_to_string(&cases_path).map_err(|e| format!("{}: {e}", cases_path.display()))?;
    let cases =
        jako_linux::cases::parse(&text).map_err(|e| format!("{CASES}:{}: {}", e.line, e.what))?;
    // The Linux view's `/` as the working directory: the image's
    // `defaults/etc` as `etc/` (ADR-0035), with an empty tmp/.
    let stage = root().join("build/m9a-reference");
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|e| format!("clean {}: {e}", stage.display()))?;
    }
    copy_tree(&root().join("initramfs/defaults/etc"), &stage.join("etc"))?;
    fs::create_dir_all(stage.join("tmp")).map_err(|e| format!("mkdir tmp: {e}"))?;
    println!(
        "m9a-reference: {} cases with {} on the host",
        cases.len(),
        busybox.display()
    );
    let mut rendered = String::new();
    // Keep the header comments.
    for line in text.lines() {
        if line.starts_with("$ ") {
            break;
        }
        rendered.push_str(line);
        rendered.push('\n');
    }
    let mut mismatches = 0;
    for case in &cases {
        let (out, status) = run_case(&busybox, &stage, case.args)?;
        let out = String::from_utf8_lossy(&out).into_owned();
        if out != case.output || status != case.status {
            mismatches += 1;
            println!(
                "MISMATCH {CASES}:{} `{}`\n  expected status {} output {:?}\n  host     status {status} output {:?}",
                case.line, case.args, case.status, case.output, out
            );
        }
        rendered.push_str(&jako_linux::cases::render(case.args, &out, status));
        rendered.push('\n');
    }
    if write {
        let rendered = rendered.trim_end_matches('\n').to_string() + "\n";
        fs::write(&cases_path, rendered).map_err(|e| format!("{}: {e}", cases_path.display()))?;
        println!("m9a-reference: wrote {CASES}");
    }
    if mismatches == 0 {
        println!("m9a-reference: all {} cases match the host", cases.len());
        Ok(())
    } else if write {
        println!("m9a-reference: {mismatches} expectation(s) updated from the host");
        Ok(())
    } else {
        Err(format!(
            "{mismatches} case(s) differ from the Linux host (`--write` takes the host's output)"
        ))
    }
}
