//! Local APIC (xAPIC, MMIO) and its timer.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::{time, vectors};
use crate::mem::addr::{PhysAddr, VirtAddr};
use crate::mem::vmm;

const ID: usize = 0x020;
const VERSION: usize = 0x030;
const TPR: usize = 0x080;
const EOI: usize = 0x0b0;
const SPURIOUS: usize = 0x0f0;
const ICR_LO: usize = 0x300;
const ICR_HI: usize = 0x310;
const LVT_TIMER: usize = 0x320;
const TIMER_INIT: usize = 0x380;
const TIMER_CURRENT: usize = 0x390;
const TIMER_DIVIDE: usize = 0x3e0;

const TIMER_PERIODIC: u32 = 1 << 17;
const MASKED: u32 = 1 << 16;
const DIVIDE_16: u32 = 0x3;

/// Timer frequency the scheduler runs at.
pub const TIMER_HZ: u64 = 1000;

static BASE: AtomicU64 = AtomicU64::new(0);
/// Timer count per period, measured by the BSP and reused by every AP.
static PERIOD: AtomicU32 = AtomicU32::new(0);

fn reg(offset: usize) -> *mut u32 {
    let base = BASE.load(Ordering::Relaxed);
    debug_assert!(base != 0, "lapic not mapped");
    (base as usize + offset) as *mut u32
}

fn read(offset: usize) -> u32 {
    // SAFETY: `reg` points into the mapped (uncached) LAPIC page.
    unsafe { reg(offset).read_volatile() }
}

fn write(offset: usize, value: u32) {
    // SAFETY: as in `read`.
    unsafe { reg(offset).write_volatile(value) }
}

/// Maps the LAPIC (the first MMIO mapping, so it lands at the start of the
/// MMIO window like in the reference), disables the legacy PICs and enables
/// this CPU's LAPIC.
pub fn init_bsp(phys: u64) {
    let va: VirtAddr = vmm::map_mmio(PhysAddr::new(phys), 0x1000).expect("lapic: map failed");
    BASE.store(va.as_u64(), Ordering::Relaxed);
    disable_pic();
    enable();
    log::info!("lapic: id {} version {:#x} at {:#x}", id(), read(VERSION) & 0xff, va);
}

/// Enables the LAPIC on the current CPU (the MMIO page is shared: each CPU
/// sees its own LAPIC at the same physical address).
pub fn enable() {
    write(SPURIOUS, 0x100 | vectors::SPURIOUS as u32);
    write(TPR, 0);
}

pub fn id() -> u32 {
    read(ID) >> 24
}

pub fn eoi() {
    write(EOI, 0);
}

/// Remaps the 8259 PICs away from the exception vectors and masks them.
fn disable_pic() {
    use super::port::outb;
    // SAFETY: standard PIC programming sequence on the PIC's own ports.
    unsafe {
        outb(0x20, 0x11);
        outb(0xa0, 0x11);
        outb(0x21, 0x20);
        outb(0xa1, 0x28);
        outb(0x21, 0x04);
        outb(0xa1, 0x02);
        outb(0x21, 0x01);
        outb(0xa1, 0x01);
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
    }
}

/// Measures the timer against the PIT (shared with TSC calibration) and
/// arms it periodic at [`TIMER_HZ`] on the BSP.
pub fn calibrate_and_start_timer() {
    write(LVT_TIMER, MASKED | vectors::TIMER as u32);
    write(TIMER_DIVIDE, DIVIDE_16);
    // The LAPIC count starts right as the PIT window opens.
    let window_ms = time::calibrate(|| write(TIMER_INIT, u32::MAX));
    let elapsed = u32::MAX - read(TIMER_CURRENT);
    let per_second = elapsed as u64 * 1000 / window_ms;
    let period = (per_second / TIMER_HZ).max(1) as u32;
    PERIOD.store(period, Ordering::Relaxed);
    log::info!(
        "lapic: timer {} MHz bus (/16), period {period} for {TIMER_HZ} Hz; tsc {} MHz",
        per_second * 16 / 1_000_000,
        time::tsc_per_ms() / 1000
    );
    start_timer();
}

/// Arms this CPU's timer with the BSP's period.
pub fn start_timer() {
    let period = PERIOD.load(Ordering::Relaxed);
    assert!(period != 0, "lapic: timer not calibrated");
    write(TIMER_DIVIDE, DIVIDE_16);
    write(LVT_TIMER, TIMER_PERIODIC | vectors::TIMER as u32);
    write(TIMER_INIT, period);
}

/// Sends an IPI and waits until the LAPIC accepted it.
pub fn send_ipi(dest_apic: u32, icr_low: u32) {
    write(ICR_HI, dest_apic << 24);
    write(ICR_LO, icr_low);
    while read(ICR_LO) & (1 << 12) != 0 {
        core::hint::spin_loop();
    }
}
