// SPDX-License-Identifier: GPL-2.0-only
//! Time: TSC calibration, and the periodic LAPIC timer.
//!
//! The TSC's rate comes from CPUID leaf 0x15 when the CPU states it
//! (crystal and ratio), else from PIT channel 2; when the PIT does not
//! count (clock-gated on some newer machines), from the HPET (M13a).

use crate::apic::{self, REG_LVT_TIMER, REG_TIMER_CURRENT, REG_TIMER_DIVIDE, REG_TIMER_INITIAL};
use crate::cpu::rdtsc;
use crate::port::Port8;
use crate::trap::TIMER_VECTOR;
use core::sync::atomic::{AtomicU64, Ordering};

const PIT_HZ: u64 = 1_193_182;
const CALIBRATION_MS: u64 = 50;
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
const DIVIDE_BY_16: u32 = 0b0011;

static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static LAPIC_HZ: AtomicU64 = AtomicU64::new(0);
/// Timer interrupts handled, per CPU.
static TICKS: [AtomicU64; crate::percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::percpu::MAX_CPUS];

fn port(p: u16) -> Port8 {
    // SAFETY: 0x42/0x43 are the PIT channel-2 data and mode ports, and 0x61 is
    // the PC speaker/gate control port. They only affect the PIT and speaker.
    unsafe { Port8::new(p) }
}

/// Measure the TSC frequency with PIT channel 2 (one-shot, gate-controlled).
fn calibrate_tsc() -> u64 {
    let (gate, mode, data) = (port(0x61), port(0x43), port(0x42));
    let count = PIT_HZ * CALIBRATION_MS / 1000;
    gate.write((gate.read() & !0x02) | 0x01); // speaker off, gate high
    mode.write(0b1011_0000); // channel 2, lo/hi byte, mode 0, binary
    data.write(count as u8);
    data.write((count >> 8) as u8);
    // Restart the count by pulsing the gate low then high.
    let g = gate.read() & !0x01;
    gate.write(g);
    gate.write(g | 0x01);
    let start = rdtsc();
    // Bounded wait: OUT2 (bit 5) goes high when the count expires.
    let mut spins: u64 = 0;
    while gate.read() & 0x20 == 0 && spins < 100_000_000 {
        spins += 1;
        core::hint::spin_loop();
    }
    if spins >= 100_000_000 {
        return 0; // the PIT never fired
    }
    (rdtsc() - start) * 1000 / CALIBRATION_MS
}

/// The TSC rate CPUID leaf 0x15 states (crystal Hz * ratio), if it does.
fn cpuid_tsc() -> Option<u64> {
    if crate::cpu::cpuid(0, 0).0 < 0x15 {
        return None;
    }
    let (den, num, crystal, _) = crate::cpu::cpuid(0x15, 0);
    (den != 0 && num != 0 && crystal != 0)
        .then(|| u64::from(crystal) * u64::from(num) / u64::from(den))
}

/// Where the HPET's registers are mapped for calibration.
const HPET_VIRT: u64 = 0xFFFF_FE00_0002_0000;

/// Measure the TSC against the HPET's main counter over 50 ms.
fn hpet_tsc() -> Option<u64> {
    use crate::mm::paging::{Flags, map_4k};
    let phys = jako_acpi::hpet(&crate::acpi::find(b"HPET")?)?;
    map_4k(HPET_VIRT, phys & !0xFFF, Flags::KERNEL_MMIO).ok()?;
    let base = HPET_VIRT + (phys & 0xFFF);
    let reg = |off: u64| base + off;
    // The HPET's register block (1 KiB) is in the page just mapped
    // uncached: general capabilities at 0, the configuration at 0x10 (bit
    // 0 starts the counter), the main counter at 0xF0.
    // SAFETY: reads the capabilities register in that mapping.
    let cap = unsafe { core::ptr::read_volatile(reg(0) as *const u64) };
    let cfg = reg(0x10) as *mut u64;
    // SAFETY: as above.
    let on = unsafe { core::ptr::read_volatile(cfg) } | 1;
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile(cfg, on) };
    let counter = reg(0xF0) as *const u64;
    let period_fs = cap >> 32;
    if period_fs == 0 || period_fs > 100_000_000 {
        return None;
    }
    let ticks = 50_000_000_000_000 / period_fs; // 50 ms
    // SAFETY: as above; reading the main counter has no side effects.
    let read = || unsafe { core::ptr::read_volatile(counter) };
    let h0 = read();
    let t0 = rdtsc();
    let mut spins = 0u64;
    while read().wrapping_sub(h0) < ticks {
        spins += 1;
        if spins > 1_000_000_000 {
            return None;
        }
        core::hint::spin_loop();
    }
    Some((rdtsc() - t0) * 20)
}

/// Calibrate the TSC and the LAPIC timer. Requires the LAPIC to be mapped.
pub(crate) fn init() {
    // `tsc=pit` or `tsc=hpet` on the command line forces a source (tests).
    let force = crate::boot::cmdline()
        .split_whitespace()
        .find_map(|w| w.strip_prefix("tsc="));
    let try_src = |name: &'static str, f: &dyn Fn() -> Option<u64>| {
        if force.is_some_and(|w| w != name) {
            return None;
        }
        f().filter(|&hz| hz > 0).map(|hz| (hz, name))
    };
    let (tsc_hz, source) = try_src("cpuid", &cpuid_tsc)
        .or_else(|| try_src("pit", &|| Some(calibrate_tsc())))
        .or_else(|| try_src("hpet", &hpet_tsc))
        .unwrap_or((1_000_000_000, "guess"));
    *TSC_SOURCE.lock() = source;
    TSC_HZ.store(tsc_hz, Ordering::Relaxed);

    // Count LAPIC timer ticks (divide by 16) over 10 ms of TSC time.
    apic::write(REG_TIMER_DIVIDE, DIVIDE_BY_16);
    apic::write(REG_LVT_TIMER, LVT_MASKED | u32::from(TIMER_VECTOR));
    apic::write(REG_TIMER_INITIAL, u32::MAX);
    busy_wait_ns(10_000_000);
    let elapsed = u32::MAX - apic::read(REG_TIMER_CURRENT);
    apic::write(REG_TIMER_INITIAL, 0);
    LAPIC_HZ.store(u64::from(elapsed) * 100, Ordering::Relaxed);
}

static TSC_SOURCE: crate::sync::IrqSpinLock<&'static str> = crate::sync::IrqSpinLock::new("none");

/// What the TSC was calibrated against: `cpuid`, `pit`, `hpet` or `guess`.
pub fn tsc_source() -> &'static str {
    *TSC_SOURCE.lock()
}

/// TSC frequency in Hz (0 before calibration).
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

/// LAPIC timer input frequency after the divider, in Hz.
pub fn lapic_timer_hz() -> u64 {
    LAPIC_HZ.load(Ordering::Relaxed)
}

/// Nanoseconds since an arbitrary point (boot), from the TSC.
pub fn now_ns() -> u64 {
    let hz = tsc_hz().max(1);
    (u128::from(rdtsc()) * 1_000_000_000 / u128::from(hz)) as u64
}

/// Spin for at least `ns` nanoseconds.
pub fn busy_wait_ns(ns: u64) {
    let hz = tsc_hz().max(1);
    let cycles = (u128::from(ns) * u128::from(hz) / 1_000_000_000) as u64;
    let start = rdtsc();
    while rdtsc().wrapping_sub(start) < cycles {
        core::hint::spin_loop();
    }
}

/// Start the calling CPU's periodic timer at `hz` interrupts per second.
/// Interrupts must be enabled separately ([`crate::cpu::enable_interrupts`]).
pub fn start_periodic(hz: u32) {
    let initial = (lapic_timer_hz() / u64::from(hz.max(1))).clamp(1, u64::from(u32::MAX));
    apic::write(REG_TIMER_DIVIDE, DIVIDE_BY_16);
    apic::write(REG_LVT_TIMER, LVT_PERIODIC | u32::from(TIMER_VECTOR));
    apic::write(REG_TIMER_INITIAL, initial as u32);
}

/// Stop the calling CPU's periodic timer.
pub fn stop() {
    apic::write(REG_LVT_TIMER, LVT_MASKED | u32::from(TIMER_VECTOR));
    apic::write(REG_TIMER_INITIAL, 0);
}

/// Timer interrupts the calling CPU has handled so far.
pub fn ticks() -> u64 {
    TICKS
        .get(crate::percpu::cpu_index())
        .map_or(0, |t| t.load(Ordering::Relaxed))
}

pub(crate) fn on_tick() {
    if let Some(t) = TICKS.get(crate::percpu::cpu_index()) {
        t.fetch_add(1, Ordering::Relaxed);
    }
}
