//! Per-CPU data, reached through the GS base while in the kernel.
//!
//! The first fields have fixed offsets used by assembly: the SYSCALL entry
//! stub reads `kernel_rsp` and stashes the user RSP in `user_rsp`.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::CpuTables;
use super::regs::{self, IA32_GS_BASE, IA32_KERNEL_GS_BASE};
use crate::sched::thread::Thread;

#[repr(C)]
pub struct PerCpu {
    /// Kernel stack top of the current thread (syscall entry). Offset 0.
    pub kernel_rsp: AtomicU64,
    /// Scratch slot for the user RSP during syscall entry. Offset 8.
    pub user_rsp: AtomicU64,
    /// Points at this struct. Offset 16.
    self_ptr: *const PerCpu,
    /// Dense CPU index (BSP = 0).
    pub index: u32,
    pub lapic_id: u32,
    pub tables: &'static CpuTables,
    /// Scheduler state; only touched by this CPU with interrupts disabled.
    pub sched: UnsafeCell<CpuSched>,
    /// Timer ticks taken on this CPU.
    pub ticks: AtomicU64,
    /// Threads switched to on this CPU (tests use it to see work spread).
    pub switches: AtomicU32,
}

/// Per-CPU scheduler bookkeeping.
#[derive(Default)]
pub struct CpuSched {
    pub current: Option<Arc<Thread>>,
    pub idle: Option<Arc<Thread>>,
    /// Thread switched away from, released (`on_cpu = false`) only once the
    /// CPU runs on the new thread's stack.
    pub prev: Option<Arc<Thread>>,
    /// Ticks left in the current thread's time slice.
    pub slice: u32,
}

// SAFETY: each PerCpu is mutated only by its own CPU (with interrupts off for
// `sched`); other CPUs only read immutable fields and atomics.
unsafe impl Sync for PerCpu {}
unsafe impl Send for PerCpu {}

pub const OFFSET_KERNEL_RSP: usize = 0;
pub const OFFSET_USER_RSP: usize = 8;
const OFFSET_SELF: usize = 16;
const _: () = assert!(core::mem::offset_of!(PerCpu, kernel_rsp) == OFFSET_KERNEL_RSP);
const _: () = assert!(core::mem::offset_of!(PerCpu, user_rsp) == OFFSET_USER_RSP);
const _: () = assert!(core::mem::offset_of!(PerCpu, self_ptr) == OFFSET_SELF);

/// Allocates this CPU's block and points GS at it.
///
/// # Safety
/// Call once per CPU, early, with interrupts disabled.
pub unsafe fn install(index: u32, lapic_id: u32, tables: &'static CpuTables) -> &'static PerCpu {
    let cpu = Box::leak(Box::new(PerCpu {
        kernel_rsp: AtomicU64::new(0),
        user_rsp: AtomicU64::new(0),
        self_ptr: core::ptr::null(),
        index,
        lapic_id,
        tables,
        sched: UnsafeCell::new(CpuSched::default()),
        ticks: AtomicU64::new(0),
        switches: AtomicU32::new(0),
    }));
    cpu.self_ptr = cpu;
    let addr = cpu as *const PerCpu as u64;
    // SAFETY: kernel GS base = our block; the "other" base (user GS) is 0.
    unsafe {
        regs::wrmsr(IA32_GS_BASE, addr);
        regs::wrmsr(IA32_KERNEL_GS_BASE, 0);
    }
    CPUS[index as usize].store(addr, Ordering::Release);
    cpu
}

pub const MAX_CPUS: usize = 64;
static CPUS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// This CPU's block. Panics before [`install`].
#[inline]
pub fn this() -> &'static PerCpu {
    let p: *const PerCpu;
    // SAFETY: GS points at our PerCpu once installed; the null check catches
    // early use (GS base 0 reads would fault anyway).
    unsafe {
        asm!("mov {}, gs:[{off}]", out(reg) p, off = const OFFSET_SELF, options(nostack, readonly, preserves_flags))
    };
    assert!(!p.is_null(), "per-CPU data not installed");
    // SAFETY: installed blocks are leaked, so 'static.
    unsafe { &*p }
}

/// Whether [`install`] ran on this CPU (GS base set).
pub fn installed() -> bool {
    regs::rdmsr(IA32_GS_BASE) != 0
}

/// All installed CPUs.
pub fn all() -> impl Iterator<Item = &'static PerCpu> {
    CPUS.iter().map_while(|c| {
        let p = c.load(Ordering::Acquire);
        // SAFETY: published by `install`, leaked.
        (p != 0).then(|| unsafe { &*(p as *const PerCpu) })
    })
}

pub fn count() -> usize {
    all().count()
}
