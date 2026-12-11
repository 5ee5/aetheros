//! Volatile access to a memory-mapped register block.

use crate::mem::addr::PhysAddr;
use crate::mem::vmm;

#[derive(Clone, Copy)]
pub struct Mmio {
    base: u64,
    size: u64,
}

impl Mmio {
    /// Maps `size` bytes of device registers at `phys` (uncached).
    pub fn map(phys: u64, size: u64) -> Option<Self> {
        let va = vmm::map_mmio(PhysAddr::new(phys), size).ok()?;
        Some(Self { base: va.as_u64(), size })
    }

    fn at<T>(&self, off: u64) -> *mut T {
        assert!(off + size_of::<T>() as u64 <= self.size, "mmio offset {off:#x} out of range");
        (self.base + off) as *mut T
    }

    pub fn read32(&self, off: u64) -> u32 {
        // SAFETY: inside the mapped register block.
        unsafe { self.at::<u32>(off).read_volatile() }
    }
    pub fn write32(&self, off: u64, v: u32) {
        // SAFETY: inside the mapped register block.
        unsafe { self.at::<u32>(off).write_volatile(v) }
    }
    pub fn read64(&self, off: u64) -> u64 {
        // Two 32-bit halves: some devices reject 64-bit MMIO accesses.
        self.read32(off) as u64 | (self.read32(off + 4) as u64) << 32
    }
    pub fn write64(&self, off: u64, v: u64) {
        self.write32(off, v as u32);
        self.write32(off + 4, (v >> 32) as u32);
    }
}

/// Polls `cond` until it holds or `ms` elapse, yielding the CPU in between.
pub fn poll(ms: u64, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = crate::arch::x86_64::time::now_ms() + ms;
    let mut spins = 0u32;
    loop {
        if cond() {
            return true;
        }
        if crate::arch::x86_64::time::now_ms() > deadline {
            return cond();
        }
        spins += 1;
        if spins.is_multiple_of(64) && crate::arch::x86_64::cpu::interrupts_enabled() {
            crate::sched::yield_now();
        } else {
            core::hint::spin_loop();
        }
    }
}
