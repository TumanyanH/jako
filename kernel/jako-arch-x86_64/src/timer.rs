// SPDX-License-Identifier: GPL-2.0-only
//! Time: TSC calibration against the PIT, and the periodic LAPIC timer.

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
    while gate.read() & 0x20 == 0 && spins < 1_000_000_000 {
        spins += 1;
        core::hint::spin_loop();
    }
    (rdtsc() - start) * 1000 / CALIBRATION_MS
}

/// Calibrate the TSC and the LAPIC timer. Requires the LAPIC to be mapped.
pub(crate) fn init() {
    let tsc_hz = calibrate_tsc();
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
