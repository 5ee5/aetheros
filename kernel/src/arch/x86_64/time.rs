//! Wall-clock time from the TSC, calibrated against PIT channel 0.
//!
//! The TSC is the kernel's clock (as in the reference after its M18 fix):
//! timer-interrupt counts are per CPU and unreliable as a clock.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use super::port::{inb, outb};

const PIT_HZ: u64 = 1_193_182;
const CALIBRATION_MS: u64 = 10;

static TSC_PER_MS: AtomicU64 = AtomicU64::new(0);
static TSC_AT_BOOT: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: rdtsc only reads the time-stamp counter.
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (hi as u64) << 32 | lo as u64
}

/// Busy-waits one PIT one-shot window and calibrates the TSC over it.
/// `start` runs right before the window opens (to start another counter).
/// Returns the window length in ms.
pub fn calibrate(start: impl FnOnce()) -> u64 {
    let ticks = (PIT_HZ * CALIBRATION_MS / 1000) as u16;
    // SAFETY: PIT channel 0 programming; nothing else uses the PIT.
    unsafe {
        outb(0x43, 0x30); // channel 0, lobyte/hibyte, mode 0 (one-shot), binary
        start();
        let t0 = rdtsc();
        outb(0x40, ticks as u8);
        outb(0x40, (ticks >> 8) as u8);
        // Read-back command: latch channel 0 status until OUT goes high.
        loop {
            outb(0x43, 0xe2);
            if inb(0x40) & 0x80 != 0 {
                break;
            }
        }
        let per_ms = ((rdtsc() - t0) / CALIBRATION_MS).max(1);
        TSC_PER_MS.store(per_ms, Ordering::Relaxed);
        TSC_AT_BOOT.compare_exchange(0, t0, Ordering::Relaxed, Ordering::Relaxed).ok();
    }
    CALIBRATION_MS
}

pub fn tsc_per_ms() -> u64 {
    TSC_PER_MS.load(Ordering::Relaxed)
}

/// Monotonic time since calibration, in nanoseconds.
pub fn now_ns() -> u64 {
    let per_ms = tsc_per_ms().max(1);
    let delta = rdtsc().saturating_sub(TSC_AT_BOOT.load(Ordering::Relaxed));
    (delta as u128 * 1_000_000 / per_ms as u128) as u64
}

pub fn now_ms() -> u64 {
    now_ns() / 1_000_000
}

/// Spins for at least `us` microseconds (for device timeouts and SMP startup).
pub fn spin_us(us: u64) {
    let end = rdtsc() + us * tsc_per_ms() / 1000;
    while rdtsc() < end {
        core::hint::spin_loop();
    }
}
