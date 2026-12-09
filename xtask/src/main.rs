// SPDX-License-Identifier: GPL-2.0-only
//! Build automation: cargo xtask build, iso, run, test-boot, test-host, spdx-check, trace-ebpf.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

mod assets;
mod corpus;
mod demo;
mod disk;
mod hw;
mod linux;
mod spdx;
mod upgrade;
mod userland;

const KERNEL_TARGET: &str = "x86_64-unknown-none";
/// Native user programs use the same target. Its default `code-model=kernel`
/// (sign-extended 32-bit absolute addresses) also covers user code linked
/// below 2 GiB, and it must match the prebuilt `core`/`alloc` under LTO. Only
/// the kernel's link script and flags are kept out (see `build_runtime`).
const USER_TARGET: &str = "x86_64-unknown-none";
const USER_RUSTFLAGS: &str = "-C relocation-model=static -C force-frame-pointers=yes";
const WASM_TARGET: &str = "wasm32-wasip1";
/// WASM apps built into the initramfs (`/bin/<name>.wasm`).
const WASM_APPS: &[&str] = &["hello", "cat", "spin", "notes", "jdocs", "analyze"];
const KERNEL_CRATE: &str = "jako-kernel";
/// Limine major version this tree is tested with (OPEN-06).
const LIMINE_MAJOR: &str = "12";
/// Exit status QEMU reports when the kernel writes `ExitCode::Success` (0x10)
/// to isa-debug-exit: `(0x10 << 1) | 1`.
const QEMU_SUCCESS: i32 = 33;
/// Exit status QEMU reports when the kernel writes `ExitCode::Failure` (0x11).
const QEMU_FAILURE: i32 = 35;
/// Status 39: the kernel asks to be booted again (M12 upgrades).
const QEMU_REBOOT: i32 = 39;
/// A guard against a hung kernel, not a performance check: the whole suite
/// takes about 80 s on 4 emulated CPUs without KVM (M9c).
const BOOT_TIMEOUT: Duration = Duration::from_secs(180);
/// QEMU `-smp` settings every boot test runs with.
const BOOT_TEST_SMP: [&str; 2] = ["1", "4,sockets=1,cores=2,threads=2"];
/// The kernel must print exactly this line on the serial console.
const BOOT_BANNER: &str = "Jako";

const HELP: &str = "\
usage: cargo xtask <command> [options]

commands:
  build        build the kernel for x86_64-unknown-none
  iso          build the kernel, runtime, WASM apps, initramfs and a BIOS+UEFI ISO
  initramfs    build only build/initramfs.tar
  run          build the ISO and boot it in QEMU (serial on stdio, Ctrl-A X to quit);
               `run [options] -- PROGRAM ARGS...` runs PROGRAM from the initramfs
               (a .wasm module runs under /sbin/wasmrt), default /bin/hello.wasm
  test-boot    headless boot test under BIOS and UEFI, with 1 and 4 CPUs;
               pass = banner + success exit
  test-upgrade M12: upgrades over many boots of one disk, with the power cut at
               each durable step and a trial that fails its health check
  test-hw [NAME...]
               M13a: the QEMU hardware matrix (pc/q35, BIOS/UEFI, virtio/AHCI/NVMe,
               PS/2 or USB input, 1-8 CPUs, x2APIC); each run ends through ACPI
               power-off or reset, with no debug-exit device
  test-install [NAME...]
               M13b: the installer ISO writes an empty 8 GiB disk (BIOS/UEFI x
               virtio/AHCI/NVMe), which then boots alone, keeps /data, and boots
               under the other firmware too
  bundle N     an update bundle carrying generation N of the current build
               (build/jako-bundle-N.img); `run --boot-disk=IMG --bundle=FILE`
               stages it, boots it on trial, and keeps it if it is healthy
  test-host    cargo test for the portable crates
  spdx-check   fail if a source file lacks an SPDX-License-Identifier header
  trace-ebpf   build the eBPF object for jako-trace-harness (nightly + bpf-linker)
  ci           spdx-check, fmt, clippy (host + kernel + harness), cargo-deny, test-host, test-boot
  m9a-reference  run the M9a busybox cases (initramfs/defaults/etc/m9a/cases.txt) on the
               Linux host with the same binary and compare byte for byte;
               --write replaces the expectations with the host's output
  m9b-gcc      M9b's heaviest case: an image with the host's gcc toolchain
               (about 70 MB more), where GNU make builds a C project with gcc and
               runs it; compared with the same build on the host (KVM recommended)
  screenshot [OUT.png]
               boot the desktop headless (with --theme, --keys) and save the screen
               as a PNG (default build/screenshot.png); KVM is used when available
  assets intake DIR
               inventory a batch of design assets: proposed slots, conversion
               checks, license, missing slots; writes DIR/INTAKE.md (ARCHITECTURE §16)
  demo         the M7 measurement: jdocs sessions, speculation off vs. on, throttled
               and fast storage, a randomized control; writes docs/results/M7.md
               (KVM recommended; --sessions=N for a shorter run)

options:
  --release    build the kernel in release mode
  --uefi       (run) boot with OVMF instead of BIOS
  --smp=N      (run) QEMU -smp value, e.g. 4 or 4,cores=2,threads=2 (default: 1)
  --mem=SIZE   (run) guest memory, e.g. 512M or 4G (default: 512M)
  --kvm        (run) use KVM (-accel kvm -cpu host) instead of TCG
  --gdb        (run) start paused with a GDB stub on :1234
  --tests      (run) boot the test-boot kernel (runs the in-kernel tests)
  --exit       (run) power off when the program ends; the exit status is the
               program's (0 only if it exited with 0)
  --no-spec    (run) boot with speculation off (kernel `spec=off`)
  --desktop    (run) boot into the desktop (M8c) in a QEMU window: Tab moves the
               focus, every key is an undo step, F12 goes back one step,
               Ctrl+Alt+Delete powers off (so do Ctrl-C or Ctrl-A X in the terminal)
  --keys=K,K   (screenshot) QEMU key names typed before the screenshot,
               e.g. --keys=l,s,ret,tab; `mouse_move DX DY` and `mouse_button N`
               move and click the PS/2 mouse
  --bundle=FILE  (run) attach an update bundle disk (`cargo xtask bundle N`)
  --data-disk=FILE  (run) attach FILE as the JakoFS data disk for /cfg and /data
               (created blank, 64 MiB, and formatted on first boot if missing)
  --theme=NAME (run) the desktop theme, one of assets/themes/ (kernel `theme=`)
  --undo-budget=MIB  (run) memory the undo ring may keep (kernel `undo_budget=`)
  --write      (m9a-reference) take the host's output as the expectation
  --sessions=N (demo) run only the first N sessions of each script
  --spec-budget=N  (run) governor budget per 10 ms period (kernel `spec_budget=N`)
  --disk=D     (run) attach a document disk at /docs: `smoke` or `demo` (generated
               corpus) or a path to a ustar image
  --blk-model=MBPS,LAT_US  (run) slow-media model for the disk (kernel `blk_model=`)
  --kernel-arg=X  (run) add X to the kernel command line (repeatable), e.g.
               --kernel-arg=jako.demo=real

environment:
  JAKO_LIMINE_DIR  Limine binaries directory  (default: /usr/share/limine)
  JAKO_LIMINE      limine host tool            (default: limine)
  JAKO_OVMF_DIR    OVMF firmware directory     (default: /usr/share/edk2/x64)
  JAKO_QEMU        QEMU binary                 (default: qemu-system-x86_64)
  JAKO_MACHINE     QEMU machine, e.g. q35,i8042=off (default: q35)
  JAKO_USB         set: attach an xHCI controller with a USB keyboard and mouse
  JAKO_BUSYBOX     static Linux busybox for /bin/busybox (default: the pinned
                   1.35.0 musl build, downloaded once into build/cache/)
  JAKO_OFFLINE     never download (test-boot then needs JAKO_BUSYBOX or the cache)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Firmware {
    Bios,
    Uefi,
}

#[derive(Debug, Default, Clone)]
struct Opts {
    release: bool,
    uefi: bool,
    /// QEMU `-smp` value for `run`.
    smp: String,
    /// Guest memory for `run`.
    mem: String,
    /// `run`: use KVM.
    kvm: bool,
    /// `run`: start paused with a GDB stub.
    gdb: bool,
    /// `run`: boot the test-boot kernel.
    tests: bool,
    /// `run`: power off when the program ends.
    exit: bool,
    /// `run`: speculation off.
    no_spec: bool,
    /// `run`: governor budget per period.
    spec_budget: Option<u32>,
    /// `run`: the document disk.
    disk: Option<String>,
    /// `run`: the slow-media model, `MBPS,LAT_US`.
    blk_model: Option<String>,
    /// `run`: extra kernel command-line words.
    kernel_args: Vec<String>,
    /// `demo`: sessions per script.
    sessions: Option<usize>,
    /// `run`: the program and its arguments (after `--`).
    program: Vec<String>,
    /// `run`: boot into the desktop (M8c) in a QEMU window.
    desktop: bool,
    /// `m9a-reference`: take the host's output as the expectation.
    write: bool,
    /// `run`: the undo memory budget in MiB.
    undo_budget: Option<u64>,
    /// `run`: the desktop theme.
    theme: Option<String>,
    /// `screenshot`: QEMU key names to type first.
    keys: Vec<String>,
    /// Put the C toolchain in the image (`m9b-gcc`, `--toolchain`).
    toolchain: bool,
    /// `run`: a JakoFS data disk image (created blank if missing).
    data_disk: Option<String>,
    /// Boot from this GPT disk image instead of the ISO (M12); made if
    /// missing.
    boot_disk: Option<String>,
    /// `run`: an update bundle disk (M12).
    bundle: Option<String>,
    /// Words that are not options (`assets intake DIR`).
    positional: Vec<String>,
}

impl Opts {
    /// The kernel command line for `run` (see `kernel_main`).
    fn cmdline(&self) -> String {
        let mut parts = Vec::new();
        if self.exit {
            parts.push(String::from("jako.exit"));
        }
        if self.no_spec {
            parts.push(String::from("spec=off"));
        }
        if let Some(b) = self.spec_budget {
            parts.push(format!("spec_budget={b}"));
        }
        if let Some(m) = &self.blk_model {
            parts.push(format!("blk_model={m}"));
        }
        if self.desktop {
            parts.push(String::from("jako.desktop"));
        }
        if let Some(b) = self.undo_budget {
            parts.push(format!("undo_budget={b}"));
        }
        if let Some(t) = &self.theme {
            parts.push(format!("theme={t}"));
        }
        // Only a blank disk is ever formatted; one with JakoFS is mounted,
        // anything else is left alone.
        if self.data_disk.is_some() {
            parts.push(String::from("data_disk=format"));
        }
        parts.extend(self.kernel_args.iter().cloned());
        if !self.program.is_empty() {
            parts.push(String::from("--"));
            parts.extend(self.program.iter().cloned());
        }
        parts.join(" ")
    }
}

pub(crate) type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        eprint!("{HELP}");
        return ExitCode::from(2);
    };
    let mut opts = Opts {
        smp: String::from("1"),
        mem: String::from("512M"),
        ..Opts::default()
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--release" => opts.release = true,
            "--uefi" => opts.uefi = true,
            "--kvm" => opts.kvm = true,
            "--gdb" => opts.gdb = true,
            "--tests" => opts.tests = true,
            "--exit" => opts.exit = true,
            "--no-spec" => opts.no_spec = true,
            "--desktop" => opts.desktop = true,
            "--write" => opts.write = true,
            "--toolchain" => opts.toolchain = true,
            a if a.starts_with("--boot-disk=") => {
                opts.boot_disk = Some(String::from(&a["--boot-disk=".len()..]));
            }
            a if a.starts_with("--bundle=") => {
                opts.bundle = Some(String::from(&a["--bundle=".len()..]));
            }
            a if a.starts_with("--data-disk=") => {
                opts.data_disk = Some(String::from(&a["--data-disk=".len()..]));
            }
            a if a.starts_with("--undo-budget=") => match a["--undo-budget=".len()..].parse() {
                Ok(n) => opts.undo_budget = Some(n),
                Err(_) => {
                    eprintln!("xtask: bad --undo-budget value in `{a}`");
                    return ExitCode::from(2);
                }
            },
            "--" => opts.program = args.by_ref().collect(),
            a if a.starts_with("--theme=") => {
                let t = &a["--theme=".len()..];
                if !jako_theme::theme_name_ok(t) {
                    eprintln!("xtask: bad --theme value in `{a}`");
                    return ExitCode::from(2);
                }
                opts.theme = Some(String::from(t));
            }
            a if a.starts_with("--keys=") => {
                opts.keys = a["--keys=".len()..]
                    .split(',')
                    .filter(|k| !k.is_empty())
                    .map(String::from)
                    .collect();
            }
            a if !a.starts_with('-') => opts.positional.push(String::from(a)),
            a if a.starts_with("--smp=") => opts.smp = String::from(&a["--smp=".len()..]),
            a if a.starts_with("--mem=") => opts.mem = String::from(&a["--mem=".len()..]),
            a if a.starts_with("--disk=") => opts.disk = Some(String::from(&a["--disk=".len()..])),
            a if a.starts_with("--sessions=") => match a["--sessions=".len()..].parse() {
                Ok(n) => opts.sessions = Some(n),
                Err(_) => {
                    eprintln!("xtask: bad --sessions value in `{a}`");
                    return ExitCode::from(2);
                }
            },
            a if a.starts_with("--kernel-arg=") => {
                opts.kernel_args
                    .push(String::from(&a["--kernel-arg=".len()..]));
            }
            a if a.starts_with("--blk-model=") => {
                opts.blk_model = Some(String::from(&a["--blk-model=".len()..]));
            }
            a if a.starts_with("--spec-budget=") => match a["--spec-budget=".len()..].parse() {
                Ok(n) => opts.spec_budget = Some(n),
                Err(_) => {
                    eprintln!("xtask: bad --spec-budget value in `{a}`");
                    return ExitCode::from(2);
                }
            },
            other => {
                eprintln!("xtask: unknown option `{other}`\n\n{HELP}");
                return ExitCode::from(2);
            }
        }
    }

    let result = match cmd.as_str() {
        "build" => build_kernel(&opts, false).map(|p| println!("kernel: {}", p.display())),
        "iso" => build_iso(&opts, false).map(|p| println!("iso: {}", p.display())),
        "disk" => {
            let out = root().join(if opts.tests {
                "build/jako-disk-test.img"
            } else {
                "build/jako-disk.img"
            });
            build_boot_disk(&opts, opts.tests, &out).map(|p| println!("disk: {}", p.display()))
        }
        "initramfs" => {
            build_initramfs(false, opts.toolchain).map(|p| println!("initramfs: {}", p.display()))
        }
        "m9b-gcc" => m9b_gcc(&opts),
        "run" => run(&opts),
        "test-boot" => test_boot(&opts),
        "test-upgrade" => upgrade::test_upgrade(&opts),
        "test-hw" => hw::test_hw(&opts),
        "test-install" => hw::test_install(&opts),
        "bundle" => {
            let generation = match opts.positional.as_slice() {
                [n] => n.parse().map_err(|_| format!("bad generation `{n}`")),
                _ => Err(String::from(
                    "usage: cargo xtask bundle N [--tests] [--kernel-arg=...]",
                )),
            };
            generation.and_then(|generation| {
                let kernel = build_kernel(&opts, opts.tests)?;
                let initramfs = build_initramfs(opts.tests, opts.toolchain)?;
                let out = root().join(format!("build/jako-bundle-{generation}.img"));
                disk::bundle(&out, generation, &opts.cmdline(), &kernel, &initramfs, 0)
                    .map(|p| println!("bundle: {}", p.display()))
            })
        }
        "test-host" => test_host(),
        "spdx-check" => spdx::check(&root()),
        "trace-ebpf" => build_trace_ebpf().map(|p| println!("ebpf object: {}", p.display())),
        "ci" => ci(&opts),
        "demo" => demo_cmd(&opts),
        "m9a-reference" => linux::reference(opts.write),
        "screenshot" => screenshot(&opts),
        "assets" => match opts.positional.as_slice() {
            [sub, dir] if sub == "intake" => assets::intake(Path::new(dir)),
            _ => Err(String::from("usage: cargo xtask assets intake DIR")),
        },
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        other => Err(format!("unknown command `{other}`\n\n{HELP}")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Workspace root (the parent of this crate's directory).
pub(crate) fn root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var).unwrap_or_else(|_| default.to_string())
}

fn cargo() -> Command {
    let mut cmd = Command::new(env_or("CARGO", "cargo"));
    cmd.current_dir(root());
    cmd
}

/// Run a command to completion, failing on a non-zero exit.
fn run_cmd(cmd: &mut Command) -> Result {
    let shown = format!("{cmd:?}");
    let status = cmd
        .status()
        .map_err(|e| format!("cannot run {shown}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{shown} failed with {status}"))
    }
}

fn build_kernel(opts: &Opts, test_boot: bool) -> Result<PathBuf> {
    let mut cmd = cargo();
    cmd.args(["build", "-p", KERNEL_CRATE, "--target", KERNEL_TARGET]);
    if opts.release {
        cmd.arg("--release");
    }
    if test_boot {
        cmd.args(["--features", "test-boot"]);
    }
    run_cmd(&mut cmd)?;
    let profile = if opts.release { "release" } else { "debug" };
    Ok(root()
        .join("target")
        .join(KERNEL_TARGET)
        .join(profile)
        .join(KERNEL_CRATE))
}

fn check_limine_version(limine: &str) -> Result {
    let out = Command::new(limine)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run `{limine} --version` (is Limine installed?): {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.split_whitespace().nth(1).unwrap_or("");
    if version.split('.').next() != Some(LIMINE_MAJOR) {
        return Err(format!(
            "Limine {LIMINE_MAJOR}.x is required, found `{}`; set JAKO_LIMINE / JAKO_LIMINE_DIR",
            text.trim()
        ));
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result {
    fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))
}

/// Native ring-3 programs in the initramfs: (crate, binary, archive path).
const NATIVE: &[(&str, &str, &str)] = &[
    ("jako-wasmrt", "wasmrt", "sbin/wasmrt"),
    ("jako-desk", "jwm", "sbin/jwm"),
    ("jako-desk", "jsh", "bin/jsh"),
    ("jako-desk", "jnote", "bin/jnote"),
    ("jako-desk", "jfiles", "bin/jfiles"),
    ("jako-desk", "jsettings", "bin/jsettings"),
    ("jako-desk", "jterm", "bin/jterm"),
];

/// Build the native ring-3 programs (the WASM runtime and the M8c desktop)
/// as static user-space ELFs. Returns (archive path, file).
///
/// A separate target dir and `RUSTFLAGS` keep the kernel's `code-model=kernel`
/// flags (from `.cargo/config.toml`) away from user code.
fn build_runtime() -> Result<Vec<(String, PathBuf)>> {
    let target_dir = root().join("target/user");
    let mut cmd = cargo();
    cmd.args(["build", "--profile", "dist", "--target", USER_TARGET]);
    let mut crates: Vec<&str> = NATIVE.iter().map(|n| n.0).collect();
    crates.dedup();
    for c in crates {
        cmd.args(["-p", c]);
    }
    run_cmd(
        cmd.env("RUSTFLAGS", USER_RUSTFLAGS)
            .env("CARGO_TARGET_DIR", &target_dir),
    )?;
    Ok(NATIVE
        .iter()
        .map(|&(_, bin, path)| {
            (
                String::from(path),
                target_dir.join(USER_TARGET).join("dist").join(bin),
            )
        })
        .collect())
}

/// Build the example WASI apps.
fn build_apps() -> Result<Vec<(String, PathBuf)>> {
    let mut cmd = cargo();
    cmd.args(["build", "--profile", "dist", "--target", WASM_TARGET]);
    for app in WASM_APPS {
        cmd.args(["-p", &format!("jako-app-{app}")]);
    }
    run_cmd(&mut cmd)?;
    Ok(WASM_APPS
        .iter()
        .map(|a| {
            (
                a.to_string(),
                root()
                    .join("target")
                    .join(WASM_TARGET)
                    .join("dist")
                    .join(format!("{a}.wasm")),
            )
        })
        .collect())
}

/// Collect files under `dir` as (archive path, bytes), sorted.
fn collect_tree(dir: &Path, prefix: &str, out: &mut Vec<(String, Vec<u8>)>) -> Result {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(std::result::Result::ok)
        .collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.path().is_dir() {
            collect_tree(&entry.path(), &path, out)?;
        } else {
            out.push((
                path,
                fs::read(entry.path()).map_err(|e| format!("{}: {e}", entry.path().display()))?,
            ));
        }
    }
    Ok(())
}

/// Build `build/initramfs.tar`:
/// - `initramfs/` from the source tree;
/// - the native programs: `/sbin/wasmrt`, `/sbin/jwm`, `/bin/jsh`, `/bin/jnote`,
///   `/bin/jfiles`, `/bin/jsettings`, `/bin/jterm`;
/// - `/bin/*.wasm`;
/// - `/bin/busybox`, the static Linux busybox for M9a (required for the
///   boot tests, `busybox_required`).
fn build_initramfs(busybox_required: bool, toolchain: bool) -> Result<PathBuf> {
    let native = build_runtime()?;
    let apps = build_apps()?;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut links: Vec<(String, String)> = Vec::new();
    collect_tree(&root().join("initramfs"), "", &mut files)?;
    let bb = linux::busybox(busybox_required)?;
    for (path, f) in userland::image(bb.as_deref(), toolchain)? {
        match f {
            userland::ImageFile::Bytes(b) => files.push((path, b)),
            userland::ImageFile::Link(t) => links.push((path, t)),
        }
    }
    for (path, file) in native {
        files.push((
            path,
            fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?,
        ));
    }
    files.extend(assets::themes()?);
    files.extend(install_files()?);
    for (name, path) in apps {
        files.push((
            format!("bin/{name}.wasm"),
            fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?,
        ));
    }
    files.sort();
    links.sort();
    let mut entries: Vec<jako_fs::tar::Entry<'_>> = files
        .iter()
        .map(|(p, d)| jako_fs::tar::Entry::file(p, d))
        .collect();
    entries.extend(links.iter().map(|(p, t)| jako_fs::tar::Entry {
        path: p,
        kind: jako_fs::tar::EntryKind::Symlink(t),
    }));
    let archive = jako_fs::tar::write(&entries).map_err(|e| format!("writing initramfs: {e:?}"))?;
    // Self-check: the kernel's parser must accept what we wrote.
    jako_fs::Fs::from_tar(&archive).map_err(|e| format!("initramfs does not parse: {e:?}"))?;
    let out = root().join("build/initramfs.tar");
    fs::create_dir_all(root().join("build")).map_err(|e| format!("mkdir build: {e}"))?;
    fs::write(&out, &archive).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "initramfs: {} files, {} KiB",
        files.len(),
        archive.len() / 1024
    );
    Ok(out)
}

/// Assemble a hybrid BIOS+UEFI ISO, following Limine's USAGE.md.
fn build_iso(opts: &Opts, test_boot: bool) -> Result<PathBuf> {
    let kernel = build_kernel(opts, test_boot)?;
    let initramfs = build_initramfs(test_boot, opts.toolchain)?;
    let limine = env_or("JAKO_LIMINE", "limine");
    let limine_dir = PathBuf::from(env_or("JAKO_LIMINE_DIR", "/usr/share/limine"));
    check_limine_version(&limine)?;

    let build = root().join("build");
    let iso_root = build.join(if test_boot {
        "iso_root-test"
    } else {
        "iso_root"
    });
    if iso_root.exists() {
        fs::remove_dir_all(&iso_root).map_err(|e| format!("clean {}: {e}", iso_root.display()))?;
    }
    let boot_limine = iso_root.join("boot/limine");
    let efi_boot = iso_root.join("EFI/BOOT");
    for dir in [&boot_limine, &efi_boot] {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }

    copy(&kernel, &iso_root.join("boot").join(KERNEL_CRATE))?;
    copy(&initramfs, &iso_root.join("boot/initramfs.tar"))?;
    // limine.conf, plus the kernel command line for `run`.
    let conf_src = root().join("kernel/jako-arch-x86_64/limine.conf");
    let mut conf =
        fs::read_to_string(&conf_src).map_err(|e| format!("{}: {e}", conf_src.display()))?;
    // The test kernel takes `--kernel-arg`s too (`test=PREFIX` filters).
    let cmdline = opts.cmdline();
    if cmdline.contains(['\n', '\r']) {
        return Err(String::from(
            "the program arguments may not contain newlines",
        ));
    }
    if !cmdline.is_empty() {
        conf.push_str(&format!("    cmdline: {cmdline}\n"));
    }
    let conf_dst = boot_limine.join("limine.conf");
    fs::write(&conf_dst, conf).map_err(|e| format!("{}: {e}", conf_dst.display()))?;
    for file in [
        "limine-bios.sys",
        "limine-bios-cd.bin",
        "limine-uefi-cd.bin",
    ] {
        copy(&limine_dir.join(file), &boot_limine.join(file))?;
    }
    for file in ["BOOTX64.EFI", "BOOTIA32.EFI"] {
        copy(&limine_dir.join(file), &efi_boot.join(file))?;
    }

    let iso = build.join(if test_boot {
        "jako-test.iso"
    } else {
        "jako.iso"
    });
    run_cmd(
        Command::new("xorriso")
            .args(["-as", "mkisofs", "-R", "-r", "-J"])
            .args(["-b", "boot/limine/limine-bios-cd.bin"])
            .args(["-no-emul-boot", "-boot-load-size", "4", "-boot-info-table"])
            .args(["-hfsplus", "-apm-block-size", "2048"])
            .args(["--efi-boot", "boot/limine/limine-uefi-cd.bin"])
            .args([
                "-efi-boot-part",
                "--efi-boot-image",
                "--protective-msdos-label",
            ])
            .arg(&iso_root)
            .arg("-o")
            .arg(&iso)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    let out = Command::new(&limine)
        .arg("bios-install")
        .arg(&iso)
        .output()
        .map_err(|e| format!("cannot run `{limine} bios-install`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`{limine} bios-install` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(iso)
}

/// `serial` is the QEMU `-serial` backend: `mon:stdio` for interactive runs
/// (Ctrl-A X quits), plain `stdio` for captured test boots.
fn qemu(iso: &Path, firmware: Firmware, smp: &str, serial: &str) -> Result<Command> {
    qemu_with_mem(iso, firmware, smp, "512M", serial)
}

fn qemu_with_mem(
    iso: &Path,
    firmware: Firmware,
    smp: &str,
    mem: &str,
    serial: &str,
) -> Result<Command> {
    qemu_cmd(iso, firmware, smp, mem, serial, false)
}

/// With `window`, QEMU shows the screen (its default display backend);
/// otherwise it runs headless (the display device still exists, so the
/// kernel gets a framebuffer either way).
fn qemu_cmd(
    iso: &Path,
    firmware: Firmware,
    smp: &str,
    mem: &str,
    serial: &str,
    window: bool,
) -> Result<Command> {
    let mut cmd = Command::new(env_or("JAKO_QEMU", "qemu-system-x86_64"));
    let machine = env_or("JAKO_MACHINE", "q35");
    cmd.args(["-M", &machine, "-m", mem, "-smp", smp]);
    // M13a: USB input instead of (or besides) PS/2.
    if std::env::var_os("JAKO_USB").is_some() {
        cmd.args(["-device", "qemu-xhci,id=xhci"])
            .args(["-device", "usb-kbd,bus=xhci.0"])
            .args(["-device", "usb-mouse,bus=xhci.0"]);
    }
    // A `.img` is a GPT boot disk (M12); anything else an ISO.
    if iso.extension().is_some_and(|e| e == "img") {
        cmd.args(disk::boot_args(iso));
    } else {
        cmd.arg("-cdrom").arg(iso);
    }
    cmd.args(["-serial", serial, "-no-reboot"])
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    if !window {
        cmd.args(["-display", "none"]);
    }
    if firmware == Firmware::Uefi {
        let ovmf = PathBuf::from(env_or("JAKO_OVMF_DIR", "/usr/share/edk2/x64"));
        // OVMF writes to its variable store, so give each run a fresh copy.
        let vars = root().join("build/OVMF_VARS.4m.fd");
        copy(&ovmf.join("OVMF_VARS.4m.fd"), &vars)?;
        cmd.arg("-drive")
            .arg(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                ovmf.join("OVMF_CODE.4m.fd").display()
            ))
            .arg("-drive")
            .arg(format!("if=pflash,format=raw,file={}", vars.display()));
    }
    Ok(cmd)
}

/// `cargo xtask m9b-gcc`: the test kernel with only the gcc case, on an
/// image that carries the toolchain.
fn m9b_gcc(opts: &Opts) -> Result {
    let mut opts = opts.clone();
    opts.tests = true;
    opts.toolchain = true;
    if opts.mem == "512M" {
        opts.mem = String::from("2G");
    }
    if !opts.kvm && Path::new("/dev/kvm").exists() && fs::File::open("/dev/kvm").is_ok() {
        opts.kvm = true;
    }
    opts.kernel_args.push(String::from("test=m9b_gcc"));
    run(&opts)
}

/// `cargo xtask screenshot`: boot the desktop without a window, type
/// `--keys`, and save the screen through QEMU's monitor (`screendump`).
fn screenshot(opts: &Opts) -> Result {
    use std::io::{BufRead, Write as _};
    let mut opts = opts.clone();
    opts.desktop = true;
    let iso = build_iso(&opts, false)?;
    let build = root().join("build");
    let serial = build.join("screenshot-serial.log");
    let sock = build.join("screenshot-monitor.sock");
    let ppm = build.join("screenshot.ppm");
    for f in [&serial, &sock, &ppm] {
        let _ = fs::remove_file(f);
    }
    let firmware = if opts.uefi {
        Firmware::Uefi
    } else {
        Firmware::Bios
    };
    let mut cmd = qemu_cmd(
        &iso,
        firmware,
        &opts.smp,
        &opts.mem,
        &format!("file:{}", serial.display()),
        false,
    )?;
    cmd.arg("-monitor")
        .arg(format!("unix:{},server,nowait", sock.display()));
    if Path::new("/dev/kvm").exists() && fs::File::open("/dev/kvm").is_ok() {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    }
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;
    let result = (|| -> Result {
        let start = Instant::now();
        loop {
            let log = fs::read_to_string(&serial).unwrap_or_default();
            if log.contains("jako: desktop running") {
                break;
            }
            if log.contains("desktop failed") || start.elapsed() > Duration::from_secs(120) {
                return Err(format!("the desktop did not start:\n{log}"));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let mon = std::os::unix::net::UnixStream::connect(&sock)
            .map_err(|e| format!("QEMU monitor: {e}"))?;
        let mut reader = std::io::BufReader::new(mon.try_clone().map_err(|e| e.to_string())?);
        let send = |c: &str| -> Result {
            (&mon)
                .write_all(format!("{c}\n").as_bytes())
                .map_err(|e| format!("QEMU monitor: {e}"))
        };
        let settle = Duration::from_millis(if opts.kvm { 800 } else { 2500 });
        std::thread::sleep(settle * 2);
        for k in &opts.keys {
            // `mouse_move DX DY` and `mouse_button N` go to the monitor as
            // they are; anything else is a key.
            if k.starts_with("mouse_") {
                send(k)?;
            } else {
                send(&format!("sendkey {k}"))?;
            }
            std::thread::sleep(settle / 2);
        }
        std::thread::sleep(settle);
        send(&format!("screendump {}", ppm.display()))?;
        let t = Instant::now();
        while !ppm.exists() || fs::metadata(&ppm).map(|m| m.len()).unwrap_or(0) < 16 {
            if t.elapsed() > Duration::from_secs(20) {
                return Err(String::from("screendump produced nothing"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(500));
        let _ = send("quit");
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        Ok(())
    })();
    let _ = child.kill();
    let _ = child.wait();
    result?;
    let out = opts
        .positional
        .first()
        .map_or_else(|| build.join("screenshot.png"), PathBuf::from);
    ppm_to_png(&ppm, &out)?;
    println!("screenshot: {}", out.display());
    Ok(())
}

/// Convert QEMU's binary PPM (`P6`, 8 bits) to PNG.
fn ppm_to_png(ppm: &Path, out: &Path) -> Result {
    let data = fs::read(ppm).map_err(|e| format!("{}: {e}", ppm.display()))?;
    let mut fields = Vec::new();
    let mut at = 0;
    while fields.len() < 4 {
        while data.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        let start = at;
        while data.get(at).is_some_and(|b| !b.is_ascii_whitespace()) {
            at += 1;
        }
        fields.push(String::from_utf8_lossy(&data[start..at]).into_owned());
    }
    at += 1;
    let (w, h): (u32, u32) = match (fields[1].parse(), fields[2].parse()) {
        (Ok(w), Ok(h)) if fields[0] == "P6" && fields[3] == "255" => (w, h),
        _ => return Err(format!("{}: not an 8-bit P6 PPM", ppm.display())),
    };
    let pixels = data
        .get(at..at + (w * h * 3) as usize)
        .ok_or("PPM is truncated")?;
    let file = fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    let mut wr = e.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(pixels).map_err(|e| e.to_string())?;
    Ok(())
}

/// Generate a corpus and write its image to `build/docs-<name>.img`
/// (rewritten only when it changes).
fn build_corpus(cfg: &corpus::Config, name: &str) -> Result<PathBuf> {
    let c = corpus::generate(cfg)?;
    let img = corpus::image(&c)?;
    let path = root().join(format!("build/docs-{name}.img"));
    if fs::read(&path).ok().as_deref() != Some(&img[..]) {
        fs::create_dir_all(root().join("build")).map_err(|e| format!("build/: {e}"))?;
        fs::write(&path, &img).map_err(|e| format!("{}: {e}", path.display()))?;
        println!(
            "xtask: corpus {name}: {} notes, {} KiB of notes, image {} KiB",
            c.notes,
            c.note_bytes >> 10,
            img.len() >> 10
        );
    }
    Ok(path)
}

/// QEMU arguments attaching `image` read-only as a legacy virtio-blk disk.
fn disk_args(image: &Path) -> Vec<String> {
    vec![
        String::from("-drive"),
        format!(
            "file={},if=none,id=docs,format=raw,readonly=on",
            image.display()
        ),
        String::from("-device"),
        String::from("virtio-blk-pci,drive=docs,disable-modern=on"),
    ]
}

/// Whether `/dev/kvm` can be opened for reading and writing.
fn kvm_usable() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

fn first_line(cmd: &mut Command) -> String {
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(String::from))
        .unwrap_or_default()
}

/// `cargo xtask demo` (M7): see `demo.rs`.
fn demo_cmd(opts: &Opts) -> Result {
    let kvm = kvm_usable();
    if !kvm {
        eprintln!(
            "xtask: demo: /dev/kvm is not usable; running under TCG. The report will be marked as not representative."
        );
    }
    let cfg = corpus::Config::demo();
    let c = corpus::generate(&cfg)?;
    let image = build_corpus(&cfg, "demo")?;
    let corpus_desc = format!(
        "{} notes of {}–{} KiB ({:.1} MiB), {} realistic and {} randomized sessions of {} keys (seed {:#x})",
        c.notes,
        cfg.min_kb,
        cfg.max_kb,
        c.note_bytes as f64 / 1048576.0,
        cfg.sessions,
        cfg.random_sessions,
        cfg.steps,
        cfg.seed
    );
    let mut base = opts.clone();
    base.release = true;
    let mut results = BTreeMap::new();
    for r in demo::runs() {
        let mut o = base.clone();
        o.no_spec = !r.spec;
        o.blk_model = r.model.map(String::from);
        o.kernel_args = vec![format!("jako.demo={}", r.script)];
        let wanted = match r.script {
            "real" => cfg.sessions,
            _ => cfg.random_sessions,
        };
        let n = opts.sessions.unwrap_or(wanted).min(wanted);
        o.kernel_args.push(format!("jako.sessions={n}"));
        let iso = build_iso(&o, false)?;
        let mut cmd = qemu_with_mem(&iso, Firmware::Bios, "4", "4G", "stdio")?;
        if kvm {
            cmd.args(["-accel", "kvm", "-cpu", "host"]);
        }
        cmd.args(disk_args(&image));
        let log = root().join(format!("build/demo-{}.log", r.name));
        let timeout = Duration::from_secs(120 + 60 * n as u64 * if kvm { 1 } else { 10 });
        let started = Instant::now();
        println!("xtask: demo: {} ({n} sessions) ...", r.name);
        let serial = demo::boot(cmd, &log, timeout)?;
        let sessions = demo::parse(&serial);
        println!(
            "xtask: demo: {}: {} sessions in {:.0}s (log {})",
            r.name,
            sessions.len(),
            started.elapsed().as_secs_f64(),
            log.display()
        );
        if sessions.len() != n {
            return Err(format!(
                "demo {}: {} of {n} sessions reported; see {}",
                r.name,
                sessions.len(),
                log.display()
            ));
        }
        results.insert(r.name.clone(), sessions);
    }
    let res = demo::Results {
        runs: results,
        corpus: corpus_desc,
        kvm,
        qemu: first_line(Command::new(env_or("JAKO_QEMU", "qemu-system-x86_64")).arg("--version")),
        cpu: fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
            })
            .unwrap_or_else(|| "unknown CPU".into()),
    };
    demo::report(&root(), &res)?;
    println!("xtask: demo: wrote docs/results/M7.md and docs/results/M7.toml");
    Ok(())
}

/// What the installer copies (M13b), under `install/` in the image:
/// Limine for UEFI (64- and 32-bit) and BIOS, and the BIOS boot code and
/// stage 2 for the installer's layout.
fn install_files() -> Result<Vec<(String, Vec<u8>)>> {
    let tool = env_or("JAKO_LIMINE", "limine");
    let dir = PathBuf::from(env_or("JAKO_LIMINE_DIR", "/usr/share/limine"));
    let mut out = Vec::new();
    for f in ["BOOTX64.EFI", "BOOTIA32.EFI", "limine-bios.sys"] {
        let p = dir.join(f);
        out.push((
            format!("install/{f}"),
            fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?,
        ));
    }
    let (code, stage2) = disk::bios_stage(
        &root().join("build/install"),
        &disk::Limine {
            dir: &dir,
            tool: &tool,
        },
    )?;
    out.push((String::from("install/bios-code.bin"), code));
    out.push((String::from("install/bios-stage2.bin"), stage2));
    Ok(out)
}

/// The bootable GPT disk image `out` (M12): generation 1 is the kernel and
/// initramfs built now.
fn build_boot_disk(opts: &Opts, test_boot: bool, out: &Path) -> Result<PathBuf> {
    let kernel = build_kernel(opts, test_boot)?;
    let initramfs = build_initramfs(test_boot, opts.toolchain)?;
    let tool = env_or("JAKO_LIMINE", "limine");
    check_limine_version(&tool)?;
    let dir = PathBuf::from(env_or("JAKO_LIMINE_DIR", "/usr/share/limine"));
    let cmdline = opts.cmdline();
    if cmdline.contains(['\n', '\r']) {
        return Err(String::from(
            "the program arguments may not contain newlines",
        ));
    }
    disk::build(
        out,
        &kernel,
        &initramfs,
        &cmdline,
        &disk::Limine {
            dir: &dir,
            tool: &tool,
        },
    )
}

fn run(opts: &Opts) -> Result {
    let kernel = build_kernel(opts, opts.tests)?;
    let iso = match &opts.boot_disk {
        Some(d) if Path::new(d).exists() => PathBuf::from(d),
        Some(d) => build_boot_disk(opts, opts.tests, Path::new(d))?,
        None => build_iso(opts, opts.tests)?,
    };
    let firmware = if opts.uefi {
        Firmware::Uefi
    } else {
        Firmware::Bios
    };
    // Serial and the QEMU monitor share stdio (Ctrl-A C switches, Ctrl-A X quits).
    // The desktop takes its keys from the QEMU window, not the terminal, so
    // there Ctrl-C in the terminal quits QEMU instead of going to the guest.
    let serial = if opts.desktop {
        "chardev:con0"
    } else {
        "mon:stdio"
    };
    let mut cmd = qemu_cmd(&iso, firmware, &opts.smp, &opts.mem, serial, opts.desktop)?;
    if opts.desktop {
        cmd.args(["-chardev", "stdio,id=con0,mux=on,signal=on"])
            .args(["-mon", "chardev=con0"]);
        println!(
            "xtask: desktop: to shut down, press Ctrl+Alt+Delete in the QEMU window, \
             close the window, or press Ctrl-C (or Ctrl-A X) here"
        );
    }
    if let Some(d) = &opts.disk {
        let image = match d.as_str() {
            "smoke" => build_corpus(&corpus::Config::smoke(), "smoke")?,
            "demo" => build_corpus(&corpus::Config::demo(), "demo")?,
            path => PathBuf::from(path),
        };
        cmd.args(disk_args(&image));
    }
    if let Some(d) = &opts.data_disk {
        let path = PathBuf::from(d);
        if !path.exists() {
            let f = fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            f.set_len(64 << 20)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            println!("xtask: created a blank 64 MiB data disk {}", path.display());
        }
        cmd.args(data_disk_args(&path));
    }
    if let Some(b) = &opts.bundle {
        cmd.args(disk::bundle_args(Path::new(b)));
    }
    if opts.kvm {
        let kvm = Path::new("/dev/kvm");
        if fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(kvm)
            .is_err()
        {
            return Err(String::from(
                "--kvm: cannot open /dev/kvm (is KVM enabled, and are you in the kvm group?)",
            ));
        }
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    }
    if opts.gdb {
        cmd.args(["-s", "-S"]);
        println!("xtask: QEMU is paused with a GDB stub on :1234. In another terminal:");
        println!(
            "xtask:   gdb {} -ex 'target remote :1234' -ex continue",
            kernel.display()
        );
    }
    if !opts.tests {
        let cmdline = opts.cmdline();
        if !cmdline.is_empty() {
            println!("xtask: kernel command line: {cmdline}");
        }
    }
    let shown = format!("{cmd:?}");
    let status = loop {
        let status = cmd
            .status()
            .map_err(|e| format!("cannot run {shown}: {e}"))?;
        // An upgrade reboots into the new generation (M12): QEMU runs
        // with -no-reboot, so boot the disk again here.
        if opts.boot_disk.is_some() && status.code() == Some(QEMU_REBOOT) {
            println!("xtask: the kernel asked to reboot; booting the disk again");
            continue;
        }
        break status;
    };
    // The kernel reports through isa-debug-exit: (code << 1) | 1.
    match status.code() {
        Some(0) => Ok(()), // quit from the monitor (Ctrl-A X)
        Some(QEMU_SUCCESS) => {
            println!("xtask: the kernel reported success");
            Ok(())
        }
        Some(QEMU_FAILURE) => Err(String::from("the kernel reported failure")),
        _ => Err(format!("{shown} failed with {status}")),
    }
}

/// Boot headless with a timeout. Pass = QEMU exits with the success code and
/// the serial log contains the banner line.
/// QEMU arguments for a writable JakoFS data disk (M11).
fn data_disk_args(image: &Path) -> Vec<String> {
    vec![
        String::from("-drive"),
        format!("file={},if=none,id=data,format=raw", image.display()),
        String::from("-device"),
        String::from("virtio-blk-pci,drive=data,disable-modern=on"),
    ]
}

/// A blank data disk image of `mib` MiB (rewritten).
fn blank_disk(name: &str, mib: u64) -> Result<PathBuf> {
    let path = root().join(format!("build/{name}"));
    let f = fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.set_len(mib << 20)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// Boot once; returns the serial log.
fn boot_with(
    iso: &Path,
    firmware: Firmware,
    smp: &str,
    disk: Option<&Path>,
    data: Option<&Path>,
) -> Result<String> {
    let cpus = smp.split(',').next().unwrap_or(smp);
    let log_path = root().join(format!("build/serial-{firmware:?}-smp{cpus}.log").to_lowercase());
    let log = fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let mut cmd = qemu(iso, firmware, smp, "stdio")?;
    if let Some(d) = disk {
        cmd.args(disk_args(d));
    }
    if let Some(d) = data {
        cmd.args(data_disk_args(d));
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;

    let start = Instant::now();
    let status = loop {
        match child
            .try_wait()
            .map_err(|e| format!("waiting for QEMU: {e}"))?
        {
            Some(status) => break Some(status),
            None if start.elapsed() > BOOT_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    // Lossy: user programs may write arbitrary bytes to the console.
    let serial = String::from_utf8_lossy(&fs::read(&log_path).unwrap_or_default()).into_owned();
    let elapsed = start.elapsed().as_secs_f32();
    println!(
        "--- serial ({firmware:?}, -smp {smp}, {elapsed:.1}s) ---\n{}\n---",
        serial.trim_end()
    );

    // Firmware (OVMF) leaves ANSI escape sequences on the console; ignore them.
    let banner = strip_ansi(&serial)
        .lines()
        .any(|l| l.trim_end_matches('\r') == BOOT_BANNER);
    match status {
        None => Err(format!(
            "{firmware:?}: timed out after {}s",
            BOOT_TIMEOUT.as_secs()
        )),
        Some(s) if s.code() != Some(QEMU_SUCCESS) => Err(format!(
            "{firmware:?}: QEMU exited with {s}, expected status {QEMU_SUCCESS} (kernel success)"
        )),
        Some(_) if !banner => Err(format!("{firmware:?}: no `{BOOT_BANNER}` line on serial")),
        Some(_) => Ok(serial),
    }
}

/// Remove ANSI/VT100 escape sequences (`ESC [ ... final-byte`, and `ESC x`).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'[').is_some() {
            // CSI: parameter/intermediate bytes, then one final byte in @..~.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    out
}

fn test_boot(opts: &Opts) -> Result {
    let iso = build_iso(opts, true)?;
    // The M7 test runs jdocs sessions on the small corpus.
    let disk = build_corpus(&corpus::Config::smoke(), "smoke")?;
    let mut failures = Vec::new();
    // One CPU, and four CPUs as two SMT cores (ADR-0023), on both firmwares.
    for smp in BOOT_TEST_SMP {
        for firmware in [Firmware::Bios, Firmware::Uefi] {
            // A fresh, blank data disk each boot (the test kernel formats it).
            let data = blank_disk("data-test.img", 32)?;
            match boot_with(&iso, firmware, smp, Some(&disk), Some(&data)) {
                Ok(_) => println!("test-boot {firmware:?} -smp {smp}: PASS"),
                Err(e) => {
                    println!("test-boot {firmware:?} -smp {smp}: FAIL: {e}");
                    failures.push(e);
                }
            }
        }
    }
    // M11: the same data disk across two boots of a kernel that runs only
    // the M11 tests: the first writes, the second must find it all.
    let mut m11 = opts.clone();
    m11.kernel_args.push(String::from("test=m11"));
    let iso = build_iso(&m11, true)?;
    let data = blank_disk("data-persist.img", 32)?;
    for (phase, want) in [(1, "m11: phase 1 written"), (2, "m11: phase 2 verified")] {
        match boot_with(&iso, Firmware::Bios, "1", None, Some(&data)) {
            Ok(serial) if serial.contains(want) => {
                println!("test-boot persistence, boot {phase}: PASS")
            }
            Ok(_) => {
                println!("test-boot persistence, boot {phase}: FAIL: no `{want}`");
                failures.push(format!("persistence boot {phase}: no `{want}`"));
            }
            Err(e) => {
                println!("test-boot persistence, boot {phase}: FAIL: {e}");
                failures.push(e);
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn test_host() -> Result {
    // Build the real WASM apps so jako-wasm can run them on the host too.
    let apps = build_apps()?;
    let dir = apps
        .first()
        .and_then(|(_, p)| p.parent().map(Path::to_path_buf))
        .ok_or("no WASM apps")?;
    // default-members = the portable crates + xtask.
    run_cmd(cargo().arg("test").env("JAKO_WASM_APPS", dir))
}

/// Builds the harness's eBPF programs. This is the only nightly build in the
/// tree (ADR-0007): `bpfel-unknown-none` needs `-Z build-std=core`, and
/// rustc links it with `bpf-linker` (`cargo install bpf-linker`).
fn build_trace_ebpf() -> Result<PathBuf> {
    let dir = root().join("tools/jako-trace-harness/ebpf");
    let target_dir = root().join("target");
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&dir)
        .args([
            "+nightly",
            "build",
            "--release",
            "-Z",
            "build-std=core",
            "--target",
            "bpfel-unknown-none",
        ])
        .env("CARGO_TARGET_DIR", &target_dir)
        // The workspace's pinned toolchain must not leak into this build.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO")
        .env_remove("RUSTC");
    run_cmd(&mut cmd)?;
    Ok(target_dir.join("bpfel-unknown-none/release/jako-trace-ebpf"))
}

fn ci(opts: &Opts) -> Result {
    spdx::check(&root())?;
    run_cmd(cargo().args(["fmt", "--all", "--check"]))?;
    run_cmd(cargo().args(["clippy", "--all-targets", "--", "-D", "warnings"]))?;
    run_cmd(cargo().args([
        "clippy",
        "-p",
        KERNEL_CRATE,
        "-p",
        "jako-arch-x86_64",
        "--target",
        KERNEL_TARGET,
        "--",
        "-D",
        "warnings",
    ]))?;
    // The boot tests are only compiled with `test-boot`; lint that build too.
    run_cmd(cargo().args([
        "clippy",
        "-p",
        KERNEL_CRATE,
        "--target",
        KERNEL_TARGET,
        "--features",
        "test-boot",
        "--",
        "-D",
        "warnings",
    ]))?;
    // User-space runtime (same flags as `build_runtime`) and the WASM apps.
    run_cmd(
        cargo()
            .args([
                "clippy",
                "-p",
                "jako-rt",
                "-p",
                "jako-wasmrt",
                "-p",
                "jako-desk",
                "--target",
                USER_TARGET,
                "--",
                "-D",
                "warnings",
            ])
            .env("RUSTFLAGS", USER_RUSTFLAGS)
            .env("CARGO_TARGET_DIR", root().join("target/user")),
    )?;
    let mut apps = cargo();
    apps.args(["clippy", "--target", WASM_TARGET]);
    for app in WASM_APPS {
        apps.args(["-p", &format!("jako-app-{app}")]);
    }
    run_cmd(apps.args(["--", "-D", "warnings"]))?;
    // The Linux trace harness is not a default member.
    run_cmd(cargo().args([
        "clippy",
        "-p",
        "jako-trace-harness",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]))?;
    run_cmd(cargo().args(["deny", "check", "licenses", "bans", "sources"]))?;
    test_host()?;
    run_cmd(cargo().args(["test", "-p", "jako-trace-harness"]))?;
    test_boot(opts)
}

#[cfg(test)]
mod tests {
    use super::strip_ansi;

    #[test]
    fn strips_csi_sequences() {
        assert_eq!(strip_ansi("\u{1b}[2J\u{1b}[001;001HJako\n"), "Jako\n");
        assert_eq!(strip_ansi("\u{1b}[=3hplain"), "plain");
        assert_eq!(strip_ansi("no escapes"), "no escapes");
    }
}
