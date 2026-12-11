//! Small CPU-control helpers.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

#[inline]
pub fn interrupts_enabled() -> bool {
    let flags: u64;
    // SAFETY: reading RFLAGS has no side effects.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags & (1 << 9) != 0
}

#[inline]
pub fn disable_interrupts() {
    // SAFETY: masking interrupts cannot violate memory safety.
    unsafe { asm!("cli", options(nomem, nostack)) };
}

#[inline]
pub fn enable_interrupts() {
    // SAFETY: the IDT is installed before anything enables interrupts.
    unsafe { asm!("sti", options(nomem, nostack)) };
}

/// Halts forever with interrupts off.
pub fn halt_forever() -> ! {
    loop {
        disable_interrupts();
        // SAFETY: hlt just waits; with IF=0 only NMIs wake us.
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// Reads the current frame pointer (RBP).
#[inline(always)]
pub fn frame_pointer() -> u64 {
    let rbp: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mov {}, rbp", out(reg) rbp, options(nomem, nostack, preserves_flags)) };
    rbp
}

/// CPUID leaf `leaf`, subleaf `sub`: (eax, ebx, ecx, edx).
pub fn cpuid(leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, sub);
    (r.eax, r.ebx, r.ecx, r.edx)
}

/// Turns on per-CPU protection and FPU features: SMEP/SMAP when supported
/// (the kernel then only touches user memory through `uaccess`), SSE state
/// handling for user programs (OSFXSR/OSXMMEXCPT), and the x87 settings
/// (MP/NE on, EM/TS off). Returns (smep, smap).
pub fn enable_features() -> (bool, bool) {
    use super::regs;
    let (_, ebx, _, _) = cpuid(7, 0);
    let smep = ebx & (1 << 7) != 0;
    let smap = ebx & (1 << 20) != 0;
    let mut cr4 = regs::cr4() | (1 << 9) | (1 << 10); // OSFXSR | OSXMMEXCPT
    if smep {
        cr4 |= 1 << 20;
    }
    if smap {
        cr4 |= 1 << 21;
    }
    let cr0 = (regs::cr0() | (1 << 1) | (1 << 5)) & !((1 << 2) | (1 << 3)); // MP NE, !EM !TS
    // SAFETY: only enables features the CPU reported; the kernel itself is
    // built soft-float and accesses user memory with STAC/CLAC.
    unsafe {
        regs::write_cr0(cr0);
        regs::write_cr4(cr4);
    }
    (smep, smap)
}

/// 64 bits that an outside observer cannot predict: RDRAND when the CPU has
/// it, otherwise the TSC and a per-call counter through SplitMix64. Good
/// enough for protocol IDs and ports; not for keys.
pub fn random_u64() -> u64 {
    if cpuid(1, 0).2 & (1 << 30) != 0 {
        for _ in 0..10 {
            let (v, ok): (u64, u8);
            // SAFETY: CPUID reported RDRAND; it only writes the registers.
            unsafe {
                asm!("rdrand {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack))
            };
            if ok != 0 {
                return v;
            }
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut z = super::time::rdtsc()
        ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed).rotate_left(29);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
