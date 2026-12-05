//! Wall-clock time: the CMOS RTC is read once at boot, then advanced with
//! the TSC clock.

use core::sync::atomic::{AtomicU64, Ordering};

use super::port::{inb, outb};
use super::time;

/// Unix time at `BOOT_NS` on the TSC clock.
static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);
static BOOT_NS: AtomicU64 = AtomicU64::new(0);

fn cmos(reg: u8) -> u8 {
    // SAFETY: CMOS index/data ports; bit 7 of the index keeps NMIs enabled.
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn read_rtc() -> Option<u64> {
    let snapshot = || {
        let mut spins = 0;
        while cmos(0x0a) & 0x80 != 0 {
            spins += 1;
            if spins > 1_000_000 {
                return None;
            }
        }
        Some([cmos(0x00), cmos(0x02), cmos(0x04), cmos(0x07), cmos(0x08), cmos(0x09), cmos(0x32)])
    };
    // Read until two snapshots agree (no update in between).
    let mut a = snapshot()?;
    loop {
        let b = snapshot()?;
        if a == b {
            break;
        }
        a = b;
    }
    let status_b = cmos(0x0b);
    let bcd = |v: u8| if status_b & 0x04 == 0 { (v & 0x0f) + (v >> 4) * 10 } else { v };
    let [sec, min, hour_raw, day, month, year, century] = a;
    let mut hour = bcd(hour_raw & 0x7f);
    if status_b & 0x02 == 0 && hour_raw & 0x80 != 0 {
        hour = (hour % 12) + 12; // 12-hour clock, PM
    }
    let century = match bcd(century) {
        c @ 19..=21 => c as i64,
        _ => 20,
    };
    let y = century * 100 + bcd(year) as i64;
    let days = days_from_civil(y, bcd(month) as u32, bcd(day) as u32);
    let secs = days * 86_400 + hour as i64 * 3600 + bcd(min) as i64 * 60 + bcd(sec) as i64;
    u64::try_from(secs).ok()
}

pub fn init() {
    let now = read_rtc().unwrap_or(0);
    BOOT_NS.store(time::now_ns(), Ordering::Relaxed);
    BOOT_UNIX.store(now, Ordering::Relaxed);
    log::info!("rtc: unix time {now}");
}

/// Seconds since the Unix epoch.
pub fn unix_time() -> u64 {
    let elapsed = time::now_ns().saturating_sub(BOOT_NS.load(Ordering::Relaxed));
    BOOT_UNIX.load(Ordering::Relaxed) + elapsed / 1_000_000_000
}

fn civil_dates() {
    crate::check_eq!(days_from_civil(1970, 1, 1), 0);
    crate::check_eq!(days_from_civil(2000, 3, 1), 11_017);
    crate::check_eq!(days_from_civil(2026, 12, 5), 20_792);
    crate::check!(unix_time() > 1_700_000_000);
}
crate::ktest!("rtc", civil_dates);
