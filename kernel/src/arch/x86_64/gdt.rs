//! Per-CPU GDT and TSS.
//!
//! The layout is part of the user ABI (SYSRET derives the user selectors from
//! STAR), so it matches the reference exactly:
//!
//! | index | selector | descriptor            |
//! |-------|----------|-----------------------|
//! | 0     | -        | null                  |
//! | 1     | 0x08     | kernel code (64-bit)  |
//! | 2     | 0x10     | kernel data           |
//! | 3-4   | 0x18     | 64-bit TSS            |
//! | 5     | 0x2b     | user data (DPL 3)     |
//! | 6     | 0x33     | user code (DPL 3)     |

use core::arch::asm;
use core::mem::size_of;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const TSS_SEL: u16 = 0x18;
pub const USER_DS: u16 = 0x2b;
pub const USER_CS: u16 = 0x33;

/// IST index (1-based, as used in IDT entries) of the double-fault stack.
pub const IST_DOUBLE_FAULT: u8 = 1;

/// 64-bit Task State Segment.
#[repr(C, packed(4))]
pub struct Tss {
    _reserved0: u32,
    /// Stack loaded on a ring 3 -> ring 0 transition.
    pub rsp0: u64,
    _rsp1: u64,
    _rsp2: u64,
    _reserved1: u64,
    /// Interrupt stack table; `ist[0]` is IST1.
    pub ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    iomap_base: u16,
}

impl Tss {
    pub const fn new() -> Self {
        Self {
            _reserved0: 0,
            rsp0: 0,
            _rsp1: 0,
            _rsp2: 0,
            _reserved1: 0,
            ist: [0; 7],
            _reserved2: 0,
            _reserved3: 0,
            // No I/O permission bitmap: user code gets no port access.
            iomap_base: size_of::<Tss>() as u16,
        }
    }
}

const fn segment(access: u64, flags: u64) -> u64 {
    // Base 0, limit 0xfffff; only access/flags matter in long mode.
    0xffff | (access << 40) | (0xf << 48) | (flags << 52)
}

#[repr(C, align(16))]
pub struct Gdt([u64; 7]);

impl Gdt {
    pub const fn new() -> Self {
        Self([
            0,
            segment(0x9a, 0xa), // kernel code: P, DPL0, code, readable; L
            segment(0x92, 0xc), // kernel data: P, DPL0, data, writable
            0,
            0,
            segment(0xf2, 0xc), // user data: P, DPL3
            segment(0xfa, 0xa), // user code: P, DPL3, L
        ])
    }

    fn set_tss(&mut self, tss: *const Tss) {
        let base = tss as u64;
        let limit = size_of::<Tss>() as u64 - 1;
        self.0[3] = (limit & 0xffff)
            | (base & 0xff_ffff) << 16
            | 0x89 << 40 // P, DPL0, type 9 = available 64-bit TSS
            | ((limit >> 16) & 0xf) << 48
            | ((base >> 24) & 0xff) << 56;
        self.0[4] = base >> 32;
    }

    /// Loads this GDT and the TSS on the current CPU and reloads every
    /// segment register.
    ///
    /// # Safety
    /// `gdt` and `tss` must point to tables that stay alive and unmoved for
    /// as long as this CPU runs (per-CPU statics or leaked allocations), and
    /// nothing else may be accessing `gdt`.
    pub unsafe fn load(gdt: *mut Gdt, tss: *const Tss) {
        // SAFETY: exclusive access guaranteed by the caller.
        let this = unsafe { &mut *gdt };
        this.set_tss(tss);
        #[repr(C, packed)]
        struct Pointer {
            limit: u16,
            base: u64,
        }
        let ptr = Pointer { limit: (size_of::<Self>() - 1) as u16, base: gdt as u64 };
        // SAFETY: the descriptors above are valid; CS is reloaded with a far
        // return, data segments with the kernel data selector. FS/GS get the
        // null selector (their bases are set through MSRs).
        unsafe {
            asm!(
                "lgdt [{ptr}]",
                "push {cs}",
                "lea {tmp}, [rip + 2f]",
                "push {tmp}",
                "retfq",
                "2:",
                "mov ds, {ds:e}",
                "mov es, {ds:e}",
                "mov ss, {ds:e}",
                "xor {tmp:e}, {tmp:e}",
                "mov fs, {tmp:e}",
                "mov gs, {tmp:e}",
                "ltr {tss:x}",
                ptr = in(reg) &ptr,
                cs = const KERNEL_CS as u64,
                ds = in(reg) KERNEL_DS as u32,
                tss = in(reg) TSS_SEL,
                tmp = out(reg) _,
            );
        }
    }
}
