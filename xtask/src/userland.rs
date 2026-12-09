// SPDX-License-Identifier: GPL-2.0-only
//! M9b: the Linux userland in the OS image (`linux/usr`, usr-merged).
//!
//! - **busybox** (the pinned M9a binary) at `linux/usr/bin/busybox`, with a
//!   symbolic link per applet the scripts use.
//! - **bash, make and git, imported from the host** with their shared
//!   libraries (found with `ldd`) and the dynamic loader, all copied into
//!   `linux/usr/lib` under the names the programs ask for. `sh` is bash.
//!   These are unmodified host binaries: they are not pinned, and the image
//!   is only built and tested locally, never published.
//! - **The reference outputs** of the M9b cases (`defaults/etc/m9b/*.sh`)
//!   come from running the same host binaries on the host, in a directory
//!   laid out like the Linux view, with the same busybox applets first on
//!   `PATH`. They are written into the image at `defaults/etc/m9b/expected/`.
//!   The test compares what Jako prints with them byte for byte.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Result, root};

/// Where the userland goes in the image.
pub const USR: &str = "linux/usr";
/// Host programs the image carries.
pub const HOST_PROGRAMS: &[&str] = &["bash", "make", "git"];
/// Host programs the image carries when the host has them (M9d); their
/// tests say they are skipped otherwise.
pub const OPTIONAL_PROGRAMS: &[&str] = &["nvim", "less", "htop"];
/// Data an optional program needs: `(program, directory under /usr,
/// top-level entries left out)`. nvim's runtime holds part of its Lua core.
pub const PROGRAM_DATA: &[(&str, &str, &[&str])] = &[(
    "nvim",
    "share/nvim/runtime",
    &["doc", "tutor", "spell", "keymap", "neovim.ico"],
)];

/// Every regular file under `dir` (following links), into `out`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Terminal descriptions the image carries (`share/terminfo/...`).
pub const TERMINFO: &[&str] = &["x/xterm-256color", "x/xterm", "l/linux", "d/dumb"];
/// busybox applets linked in `linux/usr/bin`.
pub const APPLETS: &[&str] = &[
    "awk",
    "basename",
    "cat",
    "chmod",
    "cmp",
    "cp",
    "cut",
    "date",
    "diff",
    "dirname",
    "env",
    "expr",
    "false",
    "find",
    "grep",
    "head",
    "id",
    "ln",
    "ls",
    "md5sum",
    "mkdir",
    "mv",
    "od",
    "printf",
    "pwd",
    "readlink",
    "rm",
    "rmdir",
    "sed",
    "seq",
    "sha256sum",
    "sleep",
    "sort",
    "tail",
    "tee",
    "test",
    "touch",
    "tr",
    "true",
    "uname",
    "uniq",
    "wc",
    "which",
    "xargs",
    "yes",
];
/// The M9b cases, in order (`defaults/etc/m9b/<case>.sh`).
pub const CASES: &[&str] = &["bash-basics", "bash-pipes", "make-basic", "git-basic"];
/// The environment every case runs with, on Jako and on the host.
pub const CASE_ENV: &[(&str, &str)] = &[("HOME", "/"), ("LC_ALL", "C")];

/// One file of the image.
#[derive(Debug, Clone)]
pub enum ImageFile {
    /// Contents.
    Bytes(Vec<u8>),
    /// A symbolic link to this target.
    Link(String),
}

fn which(prog: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(prog))
        .find(|p| p.is_file())
}

/// `(name the program asks for, file on the host)` for every shared library
/// and the loader of `prog`.
fn libraries(prog: &Path) -> Result<Vec<(String, PathBuf)>> {
    let out = Command::new("ldd")
        .arg(prog)
        .output()
        .map_err(|e| format!("cannot run ldd: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ldd {}: {}",
            prog.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let mut libs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        let (name, path) = match line.split_once(" => ") {
            Some((name, rest)) => (name.trim(), rest.split(" (").next().unwrap_or("").trim()),
            None => match line.split(" (").next() {
                Some(p) if p.starts_with('/') => (p, p),
                _ => continue, // linux-vdso.so.1
            },
        };
        if path.is_empty() || path == "not found" {
            return Err(format!("{}: library {name} not found", prog.display()));
        }
        // A library named by an absolute `/usr/lib/...` path (nvim's lpeg)
        // must be at that path; any other is found in `lib/`.
        let name = match name.strip_prefix("/usr/lib/") {
            Some(rest) => String::from(rest),
            None => Path::new(name)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        libs.push((name, PathBuf::from(path)));
    }
    Ok(libs)
}

/// The host programs and their libraries, or why they can't be imported.
pub fn host_programs() -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    for prog in HOST_PROGRAMS {
        let path = which(prog).ok_or_else(|| format!("no `{prog}` on the host's PATH"))?;
        files.insert(format!("bin/{prog}"), path.clone());
        for (name, lib) in libraries(&path)? {
            files.insert(format!("lib/{name}"), lib);
        }
    }
    for prog in OPTIONAL_PROGRAMS {
        // A program unpacked from a distribution package into
        // `build/host-extra/root` (not installed system-wide) counts too.
        let extra = root().join("build/host-extra/root/usr/bin").join(prog);
        let Some(path) = which(prog).or_else(|| extra.is_file().then_some(extra)) else {
            println!(
                "xtask: no `{prog}` on the host: the image goes without it (its test is skipped)"
            );
            continue;
        };
        let Ok(libs) = libraries(&path) else { continue };
        files.insert(format!("bin/{prog}"), path.clone());
        for (name, lib) in libs {
            files.insert(format!("lib/{name}"), lib);
        }
    }
    for (prog, dir, skip) in PROGRAM_DATA {
        if !files.contains_key(&format!("bin/{prog}")) {
            continue;
        }
        let host = Path::new("/usr").join(dir);
        let mut found = Vec::new();
        walk(&host, &mut found);
        for p in found {
            let Ok(rel) = p.strip_prefix(&host) else {
                continue;
            };
            let top = rel
                .components()
                .next()
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            if top.is_some_and(|t| skip.contains(&t.as_str())) {
                continue;
            }
            files.insert(format!("{dir}/{}", rel.display()), p.clone());
        }
    }
    for t in TERMINFO {
        let p = PathBuf::from(format!("/usr/share/terminfo/{t}"));
        if p.is_file() {
            files.insert(format!("share/terminfo/{t}"), p);
        }
    }
    Ok(files)
}

/// The image files of the userland: `(path in the image, file)`. With
/// `toolchain`, also gcc and everything it needs, and the `gcc-make`
/// reference (`cargo xtask m9b-gcc`).
pub fn image(busybox: Option<&Path>, toolchain: bool) -> Result<Vec<(String, ImageFile)>> {
    let mut out = Vec::new();
    if let Some(bb) = busybox {
        out.push((
            format!("{USR}/bin/busybox"),
            ImageFile::Bytes(fs::read(bb).map_err(|e| format!("{}: {e}", bb.display()))?),
        ));
        for a in APPLETS {
            out.push((
                format!("{USR}/bin/{a}"),
                ImageFile::Link(String::from("busybox")),
            ));
        }
    }
    match host_programs() {
        Ok(files) => {
            for (rel, host) in &files {
                let data = fs::read(host).map_err(|e| format!("{}: {e}", host.display()))?;
                out.push((format!("{USR}/{rel}"), ImageFile::Bytes(data)));
            }
            out.push((
                format!("{USR}/bin/sh"),
                ImageFile::Link(String::from("bash")),
            ));
            if let Some(bb) = busybox {
                let mut files = files.clone();
                if toolchain {
                    let gcc = which("gcc").ok_or("no gcc on the host for the toolchain image")?;
                    files.insert(String::from("bin/gcc"), gcc);
                }
                for (case, (output, status)) in reference(bb, &files, toolchain)? {
                    out.push((
                        format!("defaults/etc/m9b/expected/{case}.out"),
                        ImageFile::Bytes(output),
                    ));
                    out.push((
                        format!("defaults/etc/m9b/expected/{case}.status"),
                        ImageFile::Bytes(format!("{status}\n").into_bytes()),
                    ));
                }
                out.extend(c_programs("m9c", M9C)?);
                out.extend(c_programs("m9d", M9D)?);
                out.extend(m9d_screens(&files)?);
                if toolchain {
                    let project = root().join(format!("build/m9b-reference/tmp/w-{GCC_CASE}"));
                    let have: std::collections::BTreeSet<String> =
                        out.iter().map(|(p, _)| p.clone()).collect();
                    for (p, f) in toolchain_files(
                        &project,
                        &["-O2", "-Wall", "-Isrc", "src/main.c", "src/util.c"],
                    )? {
                        if !have.contains(&p) {
                            out.push((p, f));
                        }
                    }
                }
            }
        }
        Err(e) => println!("xtask: no Linux userland from the host ({e}); the M9b tests will fail"),
    }
    Ok(out)
}

/// A case's name, output and exit status.
type CaseResult = (String, (Vec<u8>, u64));

/// Run every case on the host, in a directory laid out like the Linux view.
fn reference(
    busybox: &Path,
    files: &BTreeMap<String, PathBuf>,
    toolchain: bool,
) -> Result<Vec<CaseResult>> {
    let stage = root().join("build/m9b-reference");
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|e| format!("clean {}: {e}", stage.display()))?;
    }
    let bin = stage.join("bin");
    fs::create_dir_all(&bin).map_err(|e| format!("mkdir {}: {e}", bin.display()))?;
    fs::create_dir_all(stage.join("tmp")).map_err(|e| format!("mkdir tmp: {e}"))?;
    let link = |target: &Path, name: &str| -> Result<()> {
        symlink(target, bin.join(name)).map_err(|e| format!("symlink {name}: {e}"))
    };
    // The cached download need not be executable: run a copy that is.
    let bb = bin.join("busybox");
    fs::copy(busybox, &bb).map_err(|e| format!("{}: {e}", busybox.display()))?;
    fs::set_permissions(&bb, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    for a in APPLETS {
        link(Path::new("busybox"), a)?;
    }
    for p in HOST_PROGRAMS.iter().chain(&["gcc"]) {
        if let Some(path) = files.get(&format!("bin/{p}")) {
            link(path, p)?;
        }
    }
    if let Some(bash) = files.get("bin/bash") {
        link(bash, "sh")?;
    }
    if toolchain {
        // gcc runs the assembler and the linker from PATH.
        for tool in ["as", "ld"] {
            let p = which(tool).ok_or_else(|| format!("no `{tool}` on the host"))?;
            link(&p, tool)?;
        }
    }
    let src = root().join("initramfs/defaults/etc/m9b");
    let etc = stage.join("etc/m9b");
    fs::create_dir_all(&etc).map_err(|e| format!("mkdir {}: {e}", etc.display()))?;
    for entry in fs::read_dir(&src).map_err(|e| format!("{}: {e}", src.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.path().is_file() {
            fs::copy(entry.path(), etc.join(entry.file_name())).map_err(|e| e.to_string())?;
        }
    }
    let bash = files.get("bin/bash").ok_or("no bash")?;
    let mut results = Vec::new();
    let cases: Vec<&str> = if toolchain {
        CASES.iter().copied().chain([GCC_CASE]).collect()
    } else {
        CASES.to_vec()
    };
    for case in cases {
        let out_path = stage.join(format!("{case}.out"));
        let out = fs::File::create(&out_path).map_err(|e| e.to_string())?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let status = Command::new(bash)
            .arg(etc.join("run.sh"))
            .arg(case)
            .current_dir(&stage)
            .env_clear()
            .env("PATH", bin.as_os_str())
            .envs(CASE_ENV.iter().copied())
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .status()
            .map_err(|e| format!("cannot run bash: {e}"))?;
        let code = match (status.code(), status.signal()) {
            (Some(c), _) => c as u64,
            (None, Some(s)) => 128 + s as u64,
            _ => 255,
        };
        let output = fs::read(&out_path).map_err(|e| e.to_string())?;
        results.push((String::from(case), (output, code)));
    }
    Ok(results)
}

// ---- M9c, M9d: test programs built with the host's gcc ------------------------

/// The M9c programs (`initramfs/defaults/etc/m9c/<name>.c`).
pub const M9C: &[&str] = &["threads", "signals"];

/// The M9d programs: the line-discipline test (run for a reference) and
/// the pty driver `ptyrun` (which the screen cases use; not run by itself).
pub const M9D: &[&str] = &["tty", "ptyrun"];

/// An interactive program driven through `ptyrun` (M9d).
pub struct Screen {
    /// The case name.
    pub case: &'static str,
    /// The program (a host program the image may carry).
    pub program: &'static str,
    /// Its arguments (`/etc/m9d/...` is the source tree on the host).
    pub args: &'static [&'static str],
    /// The keys `ptyrun` types (its own escapes: `\e`, `\r`, `\xNN`, `~`).
    pub keys: &'static str,
    /// A file the program leaves, printed after it ends ("" for none).
    pub leaves: &'static str,
}

/// The M9d screen cases.
pub const M9D_SCREENS: &[Screen] = &[
    Screen {
        case: "nvim",
        program: "nvim",
        args: &["--clean", "-n", "-i", "NONE"],
        keys: r"ihello from nvim\e~ofirst\x09tab\e~ggdd~:wq /tmp/m9d-nvim.txt\r",
        leaves: "/tmp/m9d-nvim.txt",
    },
    Screen {
        case: "less",
        program: "less",
        args: &["/etc/m9d/tty.c"],
        keys: r"~G~g~/epoll\r~q",
        leaves: "",
    },
    Screen {
        case: "htop",
        program: "htop",
        args: &[],
        keys: "~~~q",
        leaves: "",
    },
];

/// Run each screen case on the host through `ptyrun` for its reference:
/// `defaults/etc/m9d/expected/screen-<case>.out` and `.status`. A case
/// whose program the image lacks gets none (its test is skipped).
fn m9d_screens(files: &BTreeMap<String, PathBuf>) -> Result<Vec<(String, ImageFile)>> {
    let mut out = Vec::new();
    let ptyrun = root().join("build/m9d/ptyrun");
    if !ptyrun.is_file() {
        return Ok(out);
    }
    let home = root().join("build/m9d/home");
    fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    for s in M9D_SCREENS {
        let Some(path) = files.get(&format!("bin/{}", s.program)) else {
            continue;
        };
        if !s.leaves.is_empty() {
            let _ = fs::remove_file(s.leaves);
        }
        let args: Vec<String> = s
            .args
            .iter()
            .map(|a| match a.strip_prefix("/etc/m9d/") {
                Some(f) => root()
                    .join("initramfs/defaults/etc/m9d")
                    .join(f)
                    .display()
                    .to_string(),
                None => (*a).to_string(),
            })
            .collect();
        let mut cmd = Command::new(&ptyrun);
        if !s.leaves.is_empty() {
            cmd.args(["-o", s.leaves]);
        }
        let run = cmd
            .arg(s.keys)
            .arg(path)
            .args(&args)
            .env_clear()
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("ptyrun {}: {e}", s.case))?;
        let text = run.stdout;
        if !s.leaves.is_empty() {
            let _ = fs::remove_file(s.leaves);
        }
        // `ptyrun` made the program's home there.
        let _ = fs::remove_dir_all("/tmp/ptyrun-home");
        let code = run.status.code().unwrap_or(255);
        out.push((
            format!("defaults/etc/m9d/expected/screen-{}.out", s.case),
            ImageFile::Bytes(text),
        ));
        out.push((
            format!("defaults/etc/m9d/expected/screen-{}.status", s.case),
            ImageFile::Bytes(format!("{code}\n").into_bytes()),
        ));
    }
    Ok(out)
}

/// Build each program of `milestone` (`initramfs/defaults/etc/<milestone>/
/// <name>.c`) with the host's gcc (dynamically linked against the glibc
/// the image carries) into `linux/usr/bin/<milestone>-<name>`, run it on
/// the host, and put its output and status at
/// `defaults/etc/<milestone>/expected/<name>.out` and `.status`.
pub fn c_programs(milestone: &str, names: &[&str]) -> Result<Vec<(String, ImageFile)>> {
    let Some(gcc) = which("gcc") else {
        println!(
            "xtask: no gcc on the host: the {milestone} programs are not built (their tests will fail)"
        );
        return Ok(Vec::new());
    };
    let out_dir = root().join(format!("build/{milestone}"));
    fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let mut out = Vec::new();
    for name in names {
        let src = root().join(format!("initramfs/defaults/etc/{milestone}/{name}.c"));
        let bin = out_dir.join(name);
        let status = Command::new(&gcc)
            .args(["-O2", "-Wall", "-pthread", "-o"])
            .arg(&bin)
            .arg(&src)
            .status()
            .map_err(|e| format!("gcc: {e}"))?;
        if !status.success() {
            return Err(format!("gcc failed on {}", src.display()));
        }
        out.push((
            format!("{USR}/bin/{milestone}-{name}"),
            ImageFile::Bytes(fs::read(&bin).map_err(|e| format!("{}: {e}", bin.display()))?),
        ));
        if *name == "ptyrun" {
            continue;
        }
        let run = Command::new(&bin)
            .current_dir(&out_dir)
            .env_clear()
            .envs(CASE_ENV.iter().copied())
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}: {e}", bin.display()))?;
        let code = match (run.status.code(), run.status.signal()) {
            (Some(c), _) => c as u64,
            (None, Some(s)) => 128 + s as u64,
            _ => 255,
        };
        let mut text = run.stdout;
        text.extend_from_slice(&run.stderr);
        out.push((
            format!("defaults/etc/{milestone}/expected/{name}.out"),
            ImageFile::Bytes(text),
        ));
        out.push((
            format!("defaults/etc/{milestone}/expected/{name}.status"),
            ImageFile::Bytes(format!("{code}\n").into_bytes()),
        ));
    }
    Ok(out)
}

// ---- The C toolchain (M9b, `cargo xtask m9b-gcc`) ------------------------------

/// The M9b case that needs the toolchain.
pub const GCC_CASE: &str = "gcc-make";

/// A host path as it appears in the image: `/usr/...`, `/lib...` and
/// `/lib64/...` all live in `linux/usr` (usr-merged). `None` for anything
/// else.
fn image_path(host: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in host.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let rest = match parts.first()? {
        &"usr" => parts.get(1..)?.to_vec(),
        &"lib" | &"lib64" => {
            let mut v = vec!["lib"];
            v.extend(parts.get(1..)?);
            v
        }
        _ => return None,
    };
    let rest: Vec<&str> = rest
        .into_iter()
        .map(|c| if c == "lib64" { "lib" } else { c })
        .collect();
    Some(format!("{USR}/{}", rest.join("/")))
}

fn is_elf(path: &Path) -> bool {
    fs::read(path).is_ok_and(|b| b.starts_with(b"\x7fELF"))
}

/// The files of a linker script that are named in it: absolute paths, and
/// bare file names to look up in `dirs`.
fn script_inputs(text: &str, dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let cleaned = text.replace(['(', ')'], " ");
    for word in cleaned.split_whitespace() {
        if word.starts_with('/') {
            out.push(PathBuf::from(word));
        } else if let Some(lib) = word.strip_prefix("-l") {
            out.extend(find_lib(lib, dirs));
        } else if word.contains(".so") || word.ends_with(".a") {
            out.extend(dirs.iter().map(|d| d.join(word)).find(|p| p.exists()));
        }
    }
    out
}

fn find_lib(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for d in dirs {
        for f in [format!("lib{name}.so"), format!("lib{name}.a")] {
            let p = d.join(&f);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

/// Every host file `gcc` needs to compile and link `sources` (in `dir`):
/// the driver, the tools it runs, start files, libraries, linker scripts,
/// headers, and every shared library of each of them.
pub fn toolchain_files(dir: &Path, sources: &[&str]) -> Result<Vec<(String, ImageFile)>> {
    let gcc = which("gcc").ok_or("no gcc on the host")?;
    let out = Command::new(&gcc)
        .arg("-###")
        .args(sources)
        .args(["-o", "a.out"])
        .current_dir(dir)
        .output()
        .map_err(|e| format!("gcc -###: {e}"))?;
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let want = |p: PathBuf, files: &mut BTreeMap<String, PathBuf>| {
        if let Some(img) = p.to_str().and_then(image_path) {
            files.entry(img).or_insert(p);
        }
    };
    want(gcc.clone(), &mut files);
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut libs: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        if !line.starts_with(' ') {
            continue;
        }
        for (i, raw) in line.split_whitespace().enumerate() {
            let w = raw.trim_matches('"');
            if i == 0 && !w.contains('/') {
                if let Some(p) = which(w) {
                    want(p, &mut files);
                }
                if w == "as" {
                    // collect2 runs `ld` from the same place.
                    for ld in ["ld", "ld.bfd"] {
                        if let Some(p) = which(ld) {
                            want(p, &mut files);
                        }
                    }
                }
                continue;
            }
            let w = w.strip_prefix("-plugin-opt=").unwrap_or(w);
            if let Some(d) = w.strip_prefix("-L") {
                dirs.push(PathBuf::from(d));
            } else if let Some(l) = w.strip_prefix("-l") {
                libs.push(String::from(l));
            } else if w.starts_with('/') && Path::new(w).is_file() && !w.starts_with("/tmp/") {
                want(PathBuf::from(w), &mut files);
            }
        }
    }
    // Libraries and the linker scripts they are.
    let mut queue: Vec<PathBuf> = libs.iter().filter_map(|l| find_lib(l, &dirs)).collect();
    while let Some(p) = queue.pop() {
        if let Some(img) = p.to_str().and_then(image_path)
            && files.contains_key(&img)
        {
            continue;
        }
        want(p.clone(), &mut files);
        if let Ok(text) = fs::read_to_string(&p)
            && !text.starts_with("\u{7f}ELF")
            && (text.contains("GROUP") || text.contains("INPUT"))
        {
            queue.extend(script_inputs(&text, &dirs));
        }
    }
    // Headers.
    let deps = Command::new(&gcc)
        .arg("-M")
        .args(sources)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("gcc -M: {e}"))?;
    for w in String::from_utf8_lossy(&deps.stdout).split_whitespace() {
        if w.starts_with('/') && w.ends_with(".h") {
            want(PathBuf::from(w), &mut files);
        }
    }
    // Shared libraries of every program and plugin.
    let elves: Vec<PathBuf> = files.values().filter(|p| is_elf(p)).cloned().collect();
    for e in elves {
        if let Ok(list) = libraries(&e) {
            for (name, lib) in list {
                files.entry(format!("{USR}/lib/{name}")).or_insert(lib);
            }
        }
    }
    let mut out = Vec::new();
    for (img, host) in files {
        let data = fs::read(&host).map_err(|e| format!("{}: {e}", host.display()))?;
        out.push((img, ImageFile::Bytes(data)));
    }
    out.push((
        format!("{USR}/bin/cc"),
        ImageFile::Link(String::from("gcc")),
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::image_path;

    #[test]
    fn host_paths_map_into_the_usr_merged_image() {
        assert_eq!(
            image_path("/usr/bin/gcc").as_deref(),
            Some("linux/usr/bin/gcc")
        );
        assert_eq!(
            image_path("/usr/lib/gcc/x86_64-pc-linux-gnu/16/../../../../lib/Scrt1.o").as_deref(),
            Some("linux/usr/lib/Scrt1.o")
        );
        assert_eq!(
            image_path("/lib64/ld-linux-x86-64.so.2").as_deref(),
            Some("linux/usr/lib/ld-linux-x86-64.so.2")
        );
        assert_eq!(
            image_path("/usr/lib64/libx.so").as_deref(),
            Some("linux/usr/lib/libx.so")
        );
        assert_eq!(image_path("/etc/passwd"), None);
    }
}
