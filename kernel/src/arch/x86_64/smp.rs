//! Application-processor bring-up.
//!
//! The trampoline (below) is copied to physical 0x8000 and entered by each
//! AP via INIT-SIPI-SIPI in real mode. It switches to protected mode, enables
//! PAE/long mode/NX, turns on paging with a temporary PML4 (identity map of
//! the low 2 MiB for the trampoline itself + the shared kernel half), and
//! jumps to [`ap_entry`] on a guarded kernel stack prepared by the BSP.
//! The kernel dropped the loader's identity map, hence the temporary PML4.

use alloc::boxed::Box;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU32, Ordering};

use super::{CpuTables, cpu, idt, lapic, percpu, regs, time, tlb};
use crate::acpi;
use crate::mem::addr::{Frame, PAGE_SIZE, Page, PhysAddr};
use crate::mem::kstack::KernelStack;
use crate::mem::{pmm, vmm};

const TRAMPOLINE: u64 = 0x8000;

global_asm!(
    r#"
.section .rodata.ap_trampoline, "a"
.global ap_trampoline_start
.global ap_trampoline_data
.global ap_trampoline_end
.code16
ap_trampoline_start:
    cli
    cld
    xorw %ax, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    lgdtl (ap_gdtr - ap_trampoline_start + 0x8000)
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $0x08, $(ap_t32 - ap_trampoline_start + 0x8000)

.code32
ap_t32:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl (ap_trampoline_data - ap_trampoline_start + 0x8000), %eax
    movl %eax, %cr3
    movl %cr4, %eax
    orl $(1 << 5), %eax                 // PAE
    movl %eax, %cr4
    movl $0xC0000080, %ecx              // EFER: LME | NXE (NX before paging:
    rdmsr                               // the kernel half uses NX bits)
    orl $((1 << 8) | (1 << 11)), %eax
    wrmsr
    movl %cr0, %eax
    orl $0x80010000, %eax               // PG | WP
    movl %eax, %cr0
    ljmpl $0x18, $(ap_t64 - ap_trampoline_start + 0x8000)

.code64
ap_t64:
    movq (ap_trampoline_data - ap_trampoline_start + 0x8000 + 16), %rsp
    movq (ap_trampoline_data - ap_trampoline_start + 0x8000 + 24), %rdi
    movq (ap_trampoline_data - ap_trampoline_start + 0x8000 + 8), %rax
    xorl %ebp, %ebp
    movl $1, (ap_trampoline_data - ap_trampoline_start + 0x8000 + 32)
    jmpq *%rax

.balign 8
ap_gdt:
    .quad 0                              // null
    .quad 0x00CF9A000000FFFF             // 0x08: 32-bit code
    .quad 0x00CF92000000FFFF             // 0x10: data
    .quad 0x00AF9A000000FFFF             // 0x18: 64-bit code
ap_gdtr:
    .word ap_gdtr - ap_gdt - 1
    .long ap_gdt - ap_trampoline_start + 0x8000

.balign 8
ap_trampoline_data:
    .quad 0     // +0  temporary PML4 (below 4 GiB)
    .quad 0     // +8  64-bit entry point
    .quad 0     // +16 stack top
    .quad 0     // +24 argument (CPU index)
    .long 0     // +32 ready flag
    .long 0
ap_trampoline_end:
"#,
    options(att_syntax)
);

#[repr(C)]
struct TrampolineData {
    pml4: u64,
    entry: u64,
    stack: u64,
    arg: u64,
    ready: u32,
    _pad: u32,
}

unsafe extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_data: u8;
    static ap_trampoline_end: u8;
}

/// CPUs that finished bring-up (BSP included).
static ONLINE: AtomicU32 = AtomicU32::new(1);

pub fn online() -> u32 {
    ONLINE.load(Ordering::Acquire)
}

/// Temporary page tables for the trampoline: identity-maps 0..2 MiB and
/// shares the kernel half. Returns the frames to free afterwards.
fn build_trampoline_tables() -> [Frame; 3] {
    let low4g = 4 << 30;
    let pml4 = pmm::alloc_contiguous(1, PAGE_SIZE, low4g).expect("smp: no low memory");
    let pdpt = pmm::alloc_zeroed().expect("smp: oom");
    let pd = pmm::alloc_zeroed().expect("smp: oom");
    // SAFETY: freshly allocated frames, direct mapped, exclusively ours;
    // the kernel PML4 is only read.
    unsafe {
        let t = &mut *pml4.as_mut_ptr::<[u64; 512]>();
        let kernel = &*Frame::containing(PhysAddr::new(regs::cr3())).as_mut_ptr::<[u64; 512]>();
        t.fill(0);
        t[256..].copy_from_slice(&kernel[256..]);
        t[0] = pdpt.addr().as_u64() | 0x3;
        (&mut *pdpt.as_mut_ptr::<[u64; 512]>())[0] = pd.addr().as_u64() | 0x3;
        (&mut *pd.as_mut_ptr::<[u64; 512]>())[0] = 0x83; // 2 MiB, present, writable
    }
    [pml4, pdpt, pd]
}

/// Starts every AP listed in the MADT. Returns the number now online.
pub fn start_aps() -> u32 {
    let madt = acpi::madt();
    let bsp = lapic::id();
    // The LAPIC runs in xAPIC mode, whose IPI destination is 8 bits: an
    // x2APIC id above 255 would wrap onto another CPU (0: the BSP).
    let aps: alloc::vec::Vec<u32> = madt
        .cpus
        .iter()
        .map(|c| c.apic_id)
        .filter(|&id| id != bsp)
        .filter(|&id| {
            let ok = id <= 0xff;
            if !ok {
                log::warn!("smp: LAPIC id {id} needs x2APIC mode, not starting it");
            }
            ok
        })
        .collect();
    if aps.is_empty() {
        return 1;
    }

    // Linker-provided symbols bracketing the trampoline blob.
    let (start, data, end) = (
        &raw const ap_trampoline_start as u64,
        &raw const ap_trampoline_data as u64,
        &raw const ap_trampoline_end as u64,
    );
    let len = (end - start) as usize;
    assert!(len < PAGE_SIZE as usize);
    let dst: *mut u8 = PhysAddr::new(TRAMPOLINE).to_virt().as_mut_ptr();
    // SAFETY: 0x8000 is below 1 MiB, which the PMM never hands out.
    unsafe { core::ptr::copy_nonoverlapping(start as *const u8, dst, len) };
    let data = PhysAddr::new(TRAMPOLINE + (data - start)).to_virt().as_mut_ptr::<TrampolineData>();

    let tables = build_trampoline_tables();
    // An AP that misses its deadline may still start later, on the
    // trampoline tables: they are then kept rather than freed.
    let mut late = false;
    for (i, &apic_id) in aps.iter().enumerate() {
        if i + 1 >= percpu::MAX_CPUS {
            log::warn!("smp: more than {} CPUs, ignoring the rest", percpu::MAX_CPUS);
            break;
        }
        let stack = KernelStack::new().expect("smp: AP stack");
        let index = (i + 1) as u32;
        let before = online();
        // SAFETY: `data` points into the trampoline page; the previous AP
        // is done with it (it signalled ready).
        unsafe {
            data.write_volatile(TrampolineData {
                pml4: tables[0].addr().as_u64(),
                entry: ap_entry as *const () as u64,
                stack: stack.top().as_u64(),
                arg: index as u64,
                ready: 0,
                _pad: 0,
            });
        }
        core::mem::forget(stack); // owned by the AP for good
        lapic::send_ipi(apic_id, 0x4500); // INIT, assert
        time::spin_us(10_000);
        for _ in 0..2 {
            lapic::send_ipi(apic_id, 0x4600 | (TRAMPOLINE >> 12) as u32); // SIPI
            time::spin_us(200);
            // SAFETY: as above.
            if unsafe { (&raw const (*data).ready).read_volatile() } != 0 {
                break;
            }
        }
        // Wait for the AP to finish its Rust-side init (up to 1 s).
        let deadline = time::now_ms() + 1000;
        while online() == before && time::now_ms() < deadline {
            core::hint::spin_loop();
        }
        if online() == before {
            late = true;
            // SAFETY: as above.
            if unsafe { (&raw const (*data).ready).read_volatile() } == 0 {
                // It has not read its stack and index yet. Rewriting them
                // for the next AP could hand one stack to two CPUs if this
                // one starts late, so leave them to it and stop here.
                log::warn!(
                    "smp: CPU with LAPIC id {apic_id} did not start; not starting the remaining {}",
                    aps.len() - i - 1
                );
                break;
            }
            // It has its stack and index, so the next AP can have the page.
            log::warn!("smp: CPU with LAPIC id {apic_id} started but did not come online");
        }
    }
    if !late {
        tables.into_iter().for_each(pmm::free);
    }
    online()
}

/// 64-bit entry of an AP, on its own kernel stack, still on the trampoline
/// page tables.
extern "sysv64" fn ap_entry(index: u64) -> ! {
    // SAFETY: the kernel PML4 maps everything the AP uses from here on.
    unsafe { vmm::with_kernel(|k| k.activate()) };
    let tables: &'static CpuTables = Box::leak(Box::new(CpuTables::new()));
    // SAFETY: fresh tables owned by this CPU; interrupts are off.
    unsafe { tables.load() };
    for guard in tables.guard_pages() {
        vmm::unmap_kernel_pages(Page::new(guard), 1);
    }
    idt::load();
    // SAFETY: CR4 bits supported by any CPU that runs this kernel.
    unsafe { regs::write_cr0(regs::cr0() | regs::CR0_WP) };
    lapic::enable();
    // SAFETY: first per-CPU install on this AP, interrupts off.
    let cpu = unsafe { percpu::install(index as u32, lapic::id(), tables) };
    super::init_user_support();
    crate::sched::init_cpu("ap-boot");
    tlb::join();
    lapic::start_timer();
    log::info!("smp: cpu {} (lapic {}) online", cpu.index, cpu.lapic_id);
    ONLINE.fetch_add(1, Ordering::AcqRel);
    cpu::enable_interrupts();
    crate::sched::exit()
}

// ---------------------------------------------------------------- tests

fn threads_run_on_every_cpu() {
    use alloc::sync::Arc;
    use core::sync::atomic::AtomicU64;
    let cpus = online() as usize;
    let seen = Arc::new(AtomicU64::new(0));
    let threads: alloc::vec::Vec<_> = (0..cpus * 3)
        .map(|_| {
            let seen = seen.clone();
            crate::sched::spawn("spread", move || {
                let end = time::now_ms() + 300;
                while time::now_ms() < end {
                    seen.fetch_or(1 << percpu::this().index, Ordering::Relaxed);
                    core::hint::spin_loop();
                }
            })
        })
        .collect();
    threads.iter().for_each(|t| t.join());
    crate::check_eq!(seen.load(Ordering::Relaxed), (1u64 << cpus) - 1);
    crate::check!(percpu::all().all(|c| c.ticks.load(Ordering::Relaxed) > 0));
}
crate::ktest!("smp", threads_run_on_every_cpu);

/// Remaps a page under readers on other CPUs; without a working shootdown
/// they would keep reading the old frame through a stale TLB entry.
fn remap_seen_by_all_cpus() {
    use crate::mem::vmm::PageFlags;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicU64};
    const VA: u64 = 0xffff_9f10_0000_0000;
    let page = Page::new(crate::mem::addr::VirtAddr::new(VA));
    let (f1, f2) = (pmm::alloc_zeroed().unwrap(), pmm::alloc_zeroed().unwrap());
    // SAFETY: frames we own, through the direct map.
    unsafe {
        f1.as_mut_ptr::<u64>().write_volatile(1);
        f2.as_mut_ptr::<u64>().write_volatile(2);
    }
    let flags = PageFlags::NO_EXECUTE;
    vmm::with_kernel(|k| k.map(page, f1, flags)).unwrap();
    let saw_one = Arc::new(AtomicU64::new(0));
    let ok = Arc::new(AtomicU64::new(0));
    let go = Arc::new(AtomicBool::new(false));
    let n = online() as u64 * 2;
    let readers: alloc::vec::Vec<_> = (0..n)
        .map(|_| {
            let (saw_one, ok, go) = (saw_one.clone(), ok.clone(), go.clone());
            crate::sched::spawn("tlb-reader", move || {
                // SAFETY: the page stays mapped (to f1, then f2) throughout.
                let read = || unsafe { (VA as *const u64).read_volatile() };
                if read() == 1 {
                    saw_one.fetch_add(1, Ordering::AcqRel);
                }
                while !go.load(Ordering::Acquire) {
                    read();
                    core::hint::spin_loop();
                }
                let end = time::now_ms() + 500;
                while time::now_ms() < end {
                    if read() == 2 {
                        ok.fetch_add(1, Ordering::AcqRel);
                        return;
                    }
                }
            })
        })
        .collect();
    let end = time::now_ms() + 1000;
    while saw_one.load(Ordering::Acquire) < n && time::now_ms() < end {
        crate::sched::yield_now();
    }
    let old = vmm::with_kernel(|k| {
        let old = k.unmap(page).unwrap();
        k.map(page, f2, flags).unwrap();
        old
    });
    vmm::flush(page);
    go.store(true, Ordering::Release);
    readers.iter().for_each(|t| t.join());
    crate::check_eq!(old, f1);
    crate::check_eq!(saw_one.load(Ordering::Relaxed), n);
    crate::check_eq!(ok.load(Ordering::Relaxed), n);
    vmm::unmap_kernel_pages(page, 1); // frees f2
    pmm::free(f1);
}
crate::ktest!("smp", remap_seen_by_all_cpus);

fn concurrent_map_unmap() {
    use crate::mem::vmm::PageFlags;
    let threads: alloc::vec::Vec<_> = (0..online() as u64 * 2)
        .map(|n| {
            crate::sched::spawn("vmm-stress", move || {
                let base = 0xffff_9f20_0000_0000 + n * 0x10_0000;
                for round in 0..50u64 {
                    let page =
                        Page::new(crate::mem::addr::VirtAddr::new(base + (round % 8) * PAGE_SIZE));
                    vmm::map_kernel_pages(page, 1, PageFlags::WRITABLE | PageFlags::NO_EXECUTE)
                        .unwrap();
                    // SAFETY: just mapped, writable.
                    unsafe { page.addr().as_mut_ptr::<u64>().write_volatile(round) };
                    // SAFETY: as above.
                    assert_eq!(unsafe { page.addr().as_ptr::<u64>().read_volatile() }, round);
                    vmm::unmap_kernel_pages(page, 1);
                }
            })
        })
        .collect();
    threads.iter().for_each(|t| t.join());
    crate::check!(threads.iter().all(|t| t.state() == crate::sched::thread::State::Dead));
}
crate::ktest!("smp", concurrent_map_unmap);
