//! Interrupt descriptor table (shared by all CPUs; each CPU loads it).

use core::arch::asm;
use core::mem::size_of;

use super::gdt::{IST_DOUBLE_FAULT, KERNEL_CS};
use super::interrupts::stub_address;
use crate::sync::IrqSpinLock;

#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl Entry {
    const MISSING: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        attributes: 0,
        offset_mid: 0,
        offset_high: 0,
        reserved: 0,
    };

    fn new(handler: u64, ist: u8, dpl: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector: KERNEL_CS,
            ist,
            // P | DPL | 64-bit interrupt gate (IF cleared on entry).
            attributes: 0x80 | (dpl << 5) | 0x0e,
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

#[repr(C, align(16))]
struct Idt([Entry; 256]);

static IDT: IrqSpinLock<Idt> = IrqSpinLock::new(Idt([Entry::MISSING; 256]));

/// Fills every vector with its stub. Exceptions use the kernel stack except
/// #DF, which runs on IST1 so a blown stack still gets reported.
pub fn init() {
    let mut idt = IDT.lock();
    for v in 0..=255u8 {
        let ist = if v == 8 { IST_DOUBLE_FAULT } else { 0 };
        // #BP is reachable from ring 3 (`int3`), everything else is kernel-only.
        let dpl = if v == 3 { 3 } else { 0 };
        idt.0[v as usize] = Entry::new(stub_address(v), ist, dpl);
    }
}

/// Allows `int <vector>` from ring 3 (only the yield vector needs this).
pub fn set_user_callable(vector: u8) {
    let mut idt = IDT.lock();
    let e = &mut idt.0[vector as usize];
    e.attributes = (e.attributes & !0x60) | (3 << 5);
}

/// Loads the IDT on the current CPU.
pub fn load() {
    #[repr(C, packed)]
    struct Pointer {
        limit: u16,
        base: u64,
    }
    let idt = IDT.lock();
    let ptr = Pointer { limit: (size_of::<Idt>() - 1) as u16, base: &idt.0 as *const _ as u64 };
    // SAFETY: IDT is a static that lives forever and every entry is either a
    // valid gate or not-present.
    unsafe { asm!("lidt [{}]", in(reg) &ptr, options(readonly, nostack, preserves_flags)) };
}
