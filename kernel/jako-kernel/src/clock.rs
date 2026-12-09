// SPDX-License-Identifier: GPL-2.0-only
//! Wall-clock time (M13a): the CMOS RTC read once at boot, then the
//! monotonic clock added to it. The RTC is taken as UTC (as Linux does
//! when the hardware clock is set to UTC; Windows machines keep local
//! time there, which then shows as an offset).

use crate::arch;
use core::sync::atomic::{AtomicU64, Ordering};

/// Unix time in ns at monotonic time 0.
static EPOCH_AT_BOOT: AtomicU64 = AtomicU64::new(0);

/// Read the RTC. Returns the Unix time it gave, if it made sense.
pub fn init() -> Option<u64> {
    let century = arch::acpi::fadt().map_or(0, |f| f.century);
    let (raw, c, b) = arch::rtc::read(century);
    let secs = jako_core::time::decode_cmos(raw, c, b).unix()?;
    let now = arch::timer::now_ns();
    EPOCH_AT_BOOT.store(
        (secs * 1_000_000_000).saturating_sub(now),
        Ordering::Relaxed,
    );
    Some(secs)
}

/// Nanoseconds since the Unix epoch (since boot if the RTC was unusable).
pub fn realtime_ns() -> u64 {
    EPOCH_AT_BOOT.load(Ordering::Relaxed) + arch::timer::now_ns()
}
