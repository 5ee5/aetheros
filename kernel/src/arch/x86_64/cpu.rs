//! Small CPU-control helpers.

use core::arch::asm;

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
