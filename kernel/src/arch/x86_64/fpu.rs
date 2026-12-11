//! x87/SSE state of user threads (FXSAVE format).
//!
//! The kernel is built soft-float and never touches these registers, so
//! the state only has to be switched between user threads.

use core::arch::asm;

#[repr(C, align(16))]
#[derive(Clone)]
pub struct FpuState([u8; 512]);

impl FpuState {
    /// Power-on defaults the reference used: FCW 0x37f, MXCSR 0x1f80.
    pub fn new() -> Self {
        let mut s = Self([0; 512]);
        s.0[0..2].copy_from_slice(&0x037fu16.to_le_bytes());
        s.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        s
    }

    pub fn save(&mut self) {
        // SAFETY: 512-byte, 16-aligned buffer as FXSAVE requires.
        unsafe { asm!("fxsave64 [{}]", in(reg) self.0.as_mut_ptr(), options(nostack)) };
    }

    pub fn restore(&self) {
        // SAFETY: the buffer holds a valid FXSAVE image (from `new` or `save`).
        unsafe { asm!("fxrstor64 [{}]", in(reg) self.0.as_ptr(), options(nostack, readonly)) };
    }
}
