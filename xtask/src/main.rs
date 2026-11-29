// SPDX-License-Identifier: GPL-2.0-only
//! Build automation: cargo xtask build, iso, run, test-boot, test-host, spdx-check, trace-ebpf.
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

mod spdx;

const KERNEL_TARGET: &str = "x86_64-unknown-none";
/// Native user programs use the same target. Its default `code-model=kernel`
/// (sign-extended 32-bit absolute addresses) also covers user code linked
/// below 2 GiB, and it must match the prebuilt `core`/`alloc` under LTO. Only
/// the kernel's link script and flags are kept out (see `build_runtime`).
const USER_TARGET: &str = "x86_64-unknown-none";
const USER_RUSTFLAGS: &str = "-C relocation-model=static -C force-frame-pointers=yes";
const WASM_TARGET: &str = "wasm32-wasip1";
/// WASM apps built into the initramfs (`/bin/<name>.wasm`).
const WASM_APPS: &[&str] = &["hello", "cat", "spin", "notes", "analyze"];
const KERNEL_CRATE: &str = "jako-kernel";
/// Limine major version this tree is tested with (OPEN-06).
const LIMINE_MAJOR: &str = "12";
/// Exit status QEMU reports when the kernel writes `ExitCode::Success` (0x10)
/// to isa-debug-exit: `(0x10 << 1) | 1`.
const QEMU_SUCCESS: i32 = 33;
/// Exit status QEMU reports when the kernel writes `ExitCode::Failure` (0x11).
const QEMU_FAILURE: i32 = 35;
const BOOT_TIMEOUT: Duration = Duration::from_secs(90);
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
  test-host    cargo test for the portable crates
  spdx-check   fail if a source file lacks an SPDX-License-Identifier header
  trace-ebpf   build the eBPF object for jako-trace-harness (nightly + bpf-linker)
  ci           spdx-check, fmt, clippy (host + kernel + harness), cargo-deny, test-host, test-boot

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
  --spec-budget=N  (run) governor budget per 10 ms period (kernel `spec_budget=N`)

environment:
  JAKO_LIMINE_DIR  Limine binaries directory  (default: /usr/share/limine)
  JAKO_LIMINE      limine host tool            (default: limine)
  JAKO_OVMF_DIR    OVMF firmware directory     (default: /usr/share/edk2/x64)
  JAKO_QEMU        QEMU binary                 (default: qemu-system-x86_64)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Firmware {
    Bios,
    Uefi,
}

#[derive(Debug, Default)]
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
    /// `run`: the program and its arguments (after `--`).
    program: Vec<String>,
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
        if !self.program.is_empty() {
            parts.push(String::from("--"));
            parts.extend(self.program.iter().cloned());
        }
        parts.join(" ")
    }
}

type Result<T = ()> = std::result::Result<T, String>;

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
            "--" => opts.program = args.by_ref().collect(),
            a if a.starts_with("--smp=") => opts.smp = String::from(&a["--smp=".len()..]),
            a if a.starts_with("--mem=") => opts.mem = String::from(&a["--mem=".len()..]),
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
        "initramfs" => build_initramfs().map(|p| println!("initramfs: {}", p.display())),
        "run" => run(&opts),
        "test-boot" => test_boot(&opts),
        "test-host" => test_host(),
        "spdx-check" => spdx::check(&root()),
        "trace-ebpf" => build_trace_ebpf().map(|p| println!("ebpf object: {}", p.display())),
        "ci" => ci(&opts),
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
fn root() -> PathBuf {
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

/// Build the ring-3 WASM runtime as a static user-space ELF.
///
/// A separate target dir and `RUSTFLAGS` keep the kernel's `code-model=kernel`
/// flags (from `.cargo/config.toml`) away from user code.
fn build_runtime() -> Result<PathBuf> {
    let target_dir = root().join("target/user");
    run_cmd(
        cargo()
            .args([
                "build",
                "-p",
                "jako-wasmrt",
                "--profile",
                "dist",
                "--target",
                USER_TARGET,
            ])
            .env("RUSTFLAGS", USER_RUSTFLAGS)
            .env("CARGO_TARGET_DIR", &target_dir),
    )?;
    Ok(target_dir.join(USER_TARGET).join("dist").join("wasmrt"))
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
/// - `/sbin/wasmrt`;
/// - `/bin/*.wasm`.
fn build_initramfs() -> Result<PathBuf> {
    let runtime = build_runtime()?;
    let apps = build_apps()?;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    collect_tree(&root().join("initramfs"), "", &mut files)?;
    files.push((
        "sbin/wasmrt".into(),
        fs::read(&runtime).map_err(|e| format!("{}: {e}", runtime.display()))?,
    ));
    for (name, path) in apps {
        files.push((
            format!("bin/{name}.wasm"),
            fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?,
        ));
    }
    files.sort();
    let entries: Vec<jako_fs::tar::Entry<'_>> = files
        .iter()
        .map(|(p, d)| jako_fs::tar::Entry::file(p, d))
        .collect();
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
    let initramfs = build_initramfs()?;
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
    let cmdline = if test_boot {
        String::new()
    } else {
        opts.cmdline()
    };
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
    let mut cmd = Command::new(env_or("JAKO_QEMU", "qemu-system-x86_64"));
    cmd.args(["-M", "q35", "-m", mem, "-smp", smp])
        .arg("-cdrom")
        .arg(iso)
        .args(["-serial", serial, "-display", "none", "-no-reboot"])
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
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

fn run(opts: &Opts) -> Result {
    let kernel = build_kernel(opts, opts.tests)?;
    let iso = build_iso(opts, opts.tests)?;
    let firmware = if opts.uefi {
        Firmware::Uefi
    } else {
        Firmware::Bios
    };
    // Serial and the QEMU monitor share stdio (Ctrl-A C switches, Ctrl-A X quits).
    let mut cmd = qemu_with_mem(&iso, firmware, &opts.smp, &opts.mem, "mon:stdio")?;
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
    let status = cmd
        .status()
        .map_err(|e| format!("cannot run {shown}: {e}"))?;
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
fn boot_once(iso: &Path, firmware: Firmware, smp: &str) -> Result {
    let cpus = smp.split(',').next().unwrap_or(smp);
    let log_path = root().join(format!("build/serial-{firmware:?}-smp{cpus}.log").to_lowercase());
    let log = fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let mut child = qemu(iso, firmware, smp, "stdio")?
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
        Some(_) => Ok(()),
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
    let mut failures = Vec::new();
    // One CPU, and four CPUs as two SMT cores (ADR-0023), on both firmwares.
    for smp in BOOT_TEST_SMP {
        for firmware in [Firmware::Bios, Firmware::Uefi] {
            match boot_once(&iso, firmware, smp) {
                Ok(()) => println!("test-boot {firmware:?} -smp {smp}: PASS"),
                Err(e) => {
                    println!("test-boot {firmware:?} -smp {smp}: FAIL: {e}");
                    failures.push(e);
                }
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
