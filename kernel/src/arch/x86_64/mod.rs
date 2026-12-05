//! x86_64 architecture support.
pub mod cpu;
pub mod exceptions;
pub mod fpu;
pub mod gdt;
pub mod idt;
pub mod interrupts;
pub mod ioapic;
pub mod irq;
pub mod lapic;
pub mod percpu;
pub mod port;
pub mod qemu;
pub mod regs;
pub mod rtc;
pub mod smp;
pub mod syscall;
pub mod time;
pub mod tlb;
pub mod vectors;

use core::cell::UnsafeCell;

use gdt::{Gdt, IST_DOUBLE_FAULT, Tss};

use crate::mem::addr::VirtAddr;

/// A statically allocated stack whose lowest page is a guard page (unmapped
/// once paging is under kernel control). Only the CPU writes to it.
#[repr(C, align(4096))]
pub struct GuardedStack<const N: usize> {
    guard: UnsafeCell<[u8; 4096]>,
    stack: UnsafeCell<[u8; N]>,
}

// SAFETY: the memory is only ever used as a hardware stack by one CPU/thread
// at a time; Rust code only takes its address.
unsafe impl<const N: usize> Sync for GuardedStack<N> {}

impl<const N: usize> GuardedStack<N> {
    pub const fn new() -> Self {
        Self { guard: UnsafeCell::new([0; 4096]), stack: UnsafeCell::new([0; N]) }
    }
    pub fn guard_page(&self) -> VirtAddr {
        VirtAddr::from_ptr(self.guard.get())
    }
    pub fn top(&self) -> u64 {
        self.stack.get() as u64 + N as u64
    }
}

const DF_STACK_SIZE: usize = 16 * 1024;

/// One CPU's descriptor tables. Written only while that CPU initializes;
/// afterwards the hardware (and, for `tss.rsp0`, the scheduler on that CPU)
/// owns them.
pub struct CpuTables {
    gdt: UnsafeCell<Gdt>,
    pub(crate) tss: UnsafeCell<Tss>,
    df_stack: GuardedStack<DF_STACK_SIZE>,
}

// SAFETY: see the type docs; each instance is used by exactly one CPU.
unsafe impl Sync for CpuTables {}

impl CpuTables {
    pub const fn new() -> Self {
        Self {
            gdt: UnsafeCell::new(Gdt::new()),
            tss: UnsafeCell::new(Tss::new()),
            df_stack: GuardedStack::new(),
        }
    }

    /// Loads these tables on the current CPU.
    ///
    /// # Safety
    /// Must be called once, on the CPU that owns `self`, before it takes
    /// interrupts; `self` must live forever.
    pub unsafe fn load(&'static self) {
        // SAFETY: per the contract nothing else touches the TSS/GDT yet.
        unsafe {
            (*self.tss.get()).ist[(IST_DOUBLE_FAULT - 1) as usize] = self.df_stack.top();
            Gdt::load(self.gdt.get(), self.tss.get());
        }
    }

    pub fn guard_pages(&self) -> [VirtAddr; 1] {
        [self.df_stack.guard_page()]
    }
}

// The BSP's descriptor tables. APs get their own in stage 6.
pub static BSP_TABLES: CpuTables = CpuTables::new();

/// Installs the BSP's GDT/TSS (with the double-fault IST) and the IDT.
pub fn init_bsp() {
    // SAFETY: runs once on the BSP before interrupts or other CPUs exist.
    unsafe { BSP_TABLES.load() };
    idt::init();
    idt::load();
    // SAFETY: setting CR0.WP only makes the kernel honour read-only pages.
    unsafe { regs::write_cr0(regs::cr0() | regs::CR0_WP) };
}

/// Guard pages that live in the kernel image (BSP stacks).
pub fn bsp_guard_pages() -> [VirtAddr; 1] {
    BSP_TABLES.guard_pages()
}

/// Per-CPU user-mode support: SMEP/SMAP, SSE state, SYSCALL MSRs.
pub fn init_user_support() {
    let (smep, smap) = cpu::enable_features();
    crate::mem::uaccess::SMAP.store(smap, core::sync::atomic::Ordering::Relaxed);
    syscall::init_cpu();
    if percpu::this().index == 0 {
        log::info!("cpu: syscall/sysret ready, smep {smep}, smap {smap}");
    }
}
