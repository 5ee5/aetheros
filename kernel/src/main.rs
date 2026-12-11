//! AetherOS kernel (Rust rewrite).
#![no_std]
#![no_main]
// Subsystem APIs land ahead of their callers during the staged bring-up.
#![allow(dead_code)]

extern crate alloc;

mod acpi;
mod arch;
mod block;
mod boot;
mod console;
mod crashtest;
mod drivers;
mod fs;
mod gui;
mod ktest;
mod mem;
mod net;
mod panic;
mod proc;
mod sched;
mod sync;
mod syscall;
mod user;

use bootinfo::BootInfo;
use core::arch::naked_asm;
use log::info;

use arch::x86_64::qemu;

const BOOT_STACK_SIZE: usize = 64 * 1024;

/// Boot stack; its lowest page is an (unmapped) guard page.
static BOOT_STACK: arch::x86_64::GuardedStack<BOOT_STACK_SIZE> = arch::x86_64::GuardedStack::new();

/// Kernel entry. The loader jumps here with RDI = direct-map address of the
/// BootInfo, interrupts in whatever state firmware left them, on the firmware
/// stack (identity mapped).
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
unsafe extern "sysv64" fn _start(_boot_info: *const BootInfo) -> ! {
    naked_asm!(
        "cli",
        "lea rsp, [rip + {stack} + {size}]",
        "xor ebp, ebp",
        "call {main}",
        "ud2",
        stack = sym BOOT_STACK,
        size = const 4096 + BOOT_STACK_SIZE, // guard page + stack
        main = sym kernel_main,
    )
}

extern "sysv64" fn kernel_main(boot_info: *const BootInfo) -> ! {
    console::serial::init();
    console::logger::init(log::LevelFilter::Info);
    info!("aetheros: kernel entered");

    // SAFETY: the loader passes a direct-map pointer to a BOOT_INFO page that
    // the kernel never frees; it is validated in `boot::init`.
    boot::init(unsafe { &*boot_info });
    print_boot_summary();

    arch::x86_64::init_bsp();
    mem::early::drop_identity_map();
    let boot_guard = BOOT_STACK.guard_page();
    for guard in arch::x86_64::bsp_guard_pages().into_iter().chain([boot_guard]) {
        mem::early::unmap_kernel_page(guard);
    }
    info!("cpu: GDT, TSS and IDT loaded; identity map dropped");
    mem::init();

    let bi = boot::info();
    match console::fb::init(&bi.framebuffer) {
        Some((w, h)) => info!("fb: {w}x{h}"),
        None => info!("fb: none"),
    }

    acpi::init(bi.rsdp);
    arch::x86_64::lapic::init_bsp(acpi::madt().lapic_address);
    // SAFETY: first per-CPU install on the BSP, interrupts still off.
    unsafe {
        arch::x86_64::percpu::install(0, arch::x86_64::lapic::id(), &arch::x86_64::BSP_TABLES)
    };
    arch::x86_64::init_user_support();
    sched::init();
    arch::x86_64::lapic::calibrate_and_start_timer();
    arch::x86_64::ioapic::init();
    arch::x86_64::rtc::init();
    arch::x86_64::tlb::init();
    let cpus = arch::x86_64::smp::start_aps();
    info!("smp: {cpus} cpus online");
    drivers::ps2kbd::init();
    console::serial::enable_rx_interrupt();
    arch::x86_64::cpu::enable_interrupts();
    drivers::usb::init();
    drivers::ahci::init();
    drivers::nvme::init();
    fs::mount_root();
    net::init();
    if !boot::cmdline_flag("nogui") {
        gui::start();
    }

    info!("kernel: initialization complete");

    if let Some(which) = boot::cmdline_value("crash") {
        crashtest::run(which);
    }
    if boot::cmdline_flag("ktest") {
        ktest::run_all();
    }
    if boot::cmdline_flag("userspace") {
        user::smoke();
    }
    if boot::cmdline_flag("echo") {
        echo_console();
    }
    let init = boot::cmdline_value("init");
    if boot::cmdline_flag("test") && init.is_none() {
        qemu::exit(qemu::ExitCode::Success);
    }
    user::start_init(init);
    loop {
        // SAFETY: wait for the next interrupt (IF is set).
        unsafe { core::arch::asm!("hlt") };
    }
}

/// Interrupt-driven line echo used by the input smoke test: proves PS/2 and
/// serial input reach the console ring. `exit` ends the test run.
fn echo_console() {
    use alloc::string::String;
    info!("echo: ready");
    let mut line = String::new();
    loop {
        match console::input::pop() {
            Some(b'\r' | b'\n') => {
                info!("echo: {line}");
                if line == "exit" {
                    return;
                }
                line.clear();
            }
            Some(b) => line.push(b as char),
            // SAFETY: wait for the next interrupt (IF is set).
            None => unsafe { core::arch::asm!("hlt") },
        }
    }
}

fn print_boot_summary() {
    let bi = boot::info();
    info!("boot: cmdline \"{}\"", boot::cmdline());
    info!(
        "boot: kernel virt {:#x}..{:#x} phys {:#x}..{:#x}",
        bi.kernel_virt_start, bi.kernel_virt_end, bi.kernel_phys_start, bi.kernel_phys_end
    );
    info!("boot: rsdp {:#x}, page tables {:#x}", bi.rsdp, bi.page_table_root);
    let mut usable = 0u64;
    let mut regions = 0;
    for d in boot::memory_map() {
        regions += 1;
        if d.ty == bootinfo::memtype::CONVENTIONAL {
            usable += d.number_of_pages * 4096;
        }
    }
    info!("boot: memory map {regions} regions, {} MiB conventional", usable >> 20);
}

fn bootinfo_sane() {
    let bi = boot::info();
    check!(bi.validate().is_ok());
    check!(bi.kernel_virt_start == bootinfo::KERNEL_VMA_BASE);
    check!(bi.kernel_phys_start.is_multiple_of(4096));
    check!(boot::memory_map().any(|d| d.ty == bootinfo::memtype::KERNEL));
    check!(bi.rsdp != 0);
}
ktest!("boot", bootinfo_sane);
