// SPDX-License-Identifier: GPL-2.0-only
//! Calendar arithmetic for the real-time clock (M13a): what the CMOS RTC
//! reports, decoded and turned into seconds since the Unix epoch.

/// A wall-clock reading, already decoded to binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    /// Full year, e.g. 2026.
    pub year: u32,
    /// 1-12.
    pub month: u32,
    /// 1-31.
    pub day: u32,
    /// 0-23.
    pub hour: u32,
    /// 0-59.
    pub minute: u32,
    /// 0-59 (60 for a leap second is taken as is).
    pub second: u32,
}

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian; H. Hinnant's
/// `days_from_civil`).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl DateTime {
    /// Seconds since 1970-01-01T00:00:00Z, or `None` before the epoch or
    /// for an impossible date.
    pub fn unix(&self) -> Option<u64> {
        if !(1..=12).contains(&self.month)
            || !(1..=31).contains(&self.day)
            || self.hour > 23
            || self.minute > 59
            || self.second > 60
        {
            return None;
        }
        let days = days_from_civil(i64::from(self.year), self.month, self.day);
        let s = days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second);
        u64::try_from(s).ok()
    }
}

/// A BCD byte to binary.
pub fn bcd(v: u8) -> u32 {
    u32::from(v & 0x0F) + 10 * u32::from(v >> 4)
}

/// Decode raw CMOS registers: `[sec, min, hour, day, month, year]`, the
/// century register (0 if the platform has none: 20xx is assumed) and
/// status register B (bit 2: binary; bit 1: 24-hour).
pub fn decode_cmos(raw: [u8; 6], century: u8, status_b: u8) -> DateTime {
    let binary = status_b & 4 != 0;
    let h24 = status_b & 2 != 0;
    let conv = |v: u8| if binary { u32::from(v) } else { bcd(v) };
    let pm = !h24 && raw[2] & 0x80 != 0;
    let mut hour = conv(raw[2] & 0x7F);
    if !h24 {
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let yy = conv(raw[5]);
    let cc = if century == 0 { 20 } else { conv(century) };
    DateTime {
        year: cc * 100 + yy,
        month: conv(raw[4]),
        day: conv(raw[3]),
        hour,
        minute: conv(raw[1]),
        second: conv(raw[0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        let t = DateTime {
            year: 2026,
            month: 12,
            day: 9,
            hour: 23,
            minute: 59,
            second: 7,
        };
        // date -u -d 2026-12-09T23:59:07Z +%s
        assert_eq!(t.unix(), Some(1_796_860_747));
        assert_eq!(DateTime { month: 13, ..t }.unix(), None);
        assert_eq!(DateTime { year: 1969, ..t }.unix(), None);
    }

    #[test]
    fn cmos_bcd_and_12_hour() {
        // 2024-02-29 11:05:09 PM, BCD, 12-hour, century register 0x20.
        let d = decode_cmos([0x09, 0x05, 0x91, 0x29, 0x02, 0x24], 0x20, 0);
        assert_eq!(
            d,
            DateTime {
                year: 2024,
                month: 2,
                day: 29,
                hour: 23,
                minute: 5,
                second: 9
            }
        );
        // 12 AM is hour 0; binary mode.
        let d = decode_cmos([1, 2, 0x80 | 12, 3, 4, 26], 0, 4);
        assert_eq!((d.year, d.hour), (2026, 12));
        let d = decode_cmos([1, 2, 12, 3, 4, 26], 0, 4);
        assert_eq!(d.hour, 0);
    }
}
