//! CPU exception handling (vectors 0-31).

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

use super::interrupts::TrapFrame;
use super::regs;
use crate::console::serial::PanicWriter;

const NAMES: [&str; 32] = [
    "divide error (#DE)",
    "debug (#DB)",
    "non-maskable interrupt",
    "breakpoint (#BP)",
    "overflow (#OF)",
    "bound range exceeded (#BR)",
    "invalid opcode (#UD)",
    "device not available (#NM)",
    "double fault (#DF)",
    "coprocessor segment overrun",
    "invalid TSS (#TS)",
    "segment not present (#NP)",
    "stack-segment fault (#SS)",
    "general protection fault (#GP)",
    "page fault (#PF)",
    "reserved 15",
    "x87 floating-point (#MF)",
    "alignment check (#AC)",
    "machine check (#MC)",
    "SIMD floating-point (#XM)",
    "virtualization (#VE)",
    "control protection (#CP)",
    "reserved 22",
    "reserved 23",
    "reserved 24",
    "reserved 25",
    "reserved 26",
    "reserved 27",
    "hypervisor injection (#HV)",
    "VMM communication (#VC)",
    "security (#SX)",
    "reserved 31",
];

/// Number of `int3` traps taken (for tests).
pub static BREAKPOINTS: AtomicU64 = AtomicU64::new(0);

pub fn handle(f: &mut TrapFrame) {
    match f.vector {
        3 => {
            // Trap: RIP already points past the int3; just resume.
            BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
        }
        // A user-copy routine touched a bad user address: resume at its
        // fixup, which reports EFAULT.
        13 | 14
            if !f.is_user()
                && let Some(fixup) = crate::mem::uaccess::extable_lookup(f.rip) =>
        {
            f.rip = fixup;
        }
        _ if f.is_user() => crate::proc::user_fault(f, NAMES[f.vector as usize & 31], regs::cr2()),
        _ => fatal(f),
    }
}

/// Reports an unrecoverable exception and stops the machine.
fn fatal(f: &TrapFrame) -> ! {
    let name = NAMES[f.vector as usize & 31];
    let mut w = PanicWriter;
    let _ = writeln!(
        w,
        "\nkernel panic: {name} in {} mode",
        if f.is_user() { "user" } else { "kernel" }
    );
    if f.vector == 8 {
        let _ = writeln!(w, "  #DF on IST1 (stack overflow or fault during exception delivery)");
    }
    let _ = write!(
        w,
        "  rip={:#018x} err={:#x} cs={:#x} rflags={:#x} rsp={:#018x}",
        f.rip, f.error_code, f.cs, f.rflags, f.rsp
    );
    if f.vector == 14 {
        let _ = write!(w, " cr2={:#018x} ({})", regs::cr2(), describe_pf(f.error_code));
    }
    let _ = writeln!(w);
    let _ = writeln!(
        w,
        "  rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x}",
        f.rax, f.rbx, f.rcx, f.rdx
    );
    let _ = writeln!(
        w,
        "  rsi={:#018x} rdi={:#018x} rbp={:#018x} r8 ={:#018x}",
        f.rsi, f.rdi, f.rbp, f.r8
    );
    let _ = writeln!(
        w,
        "  r9 ={:#018x} r10={:#018x} r11={:#018x} r12={:#018x}",
        f.r9, f.r10, f.r11, f.r12
    );
    let _ = writeln!(
        w,
        "  r13={:#018x} r14={:#018x} r15={:#018x} cr3={:#018x}",
        f.r13,
        f.r14,
        f.r15,
        regs::cr3()
    );
    crate::panic::backtrace(&mut w, Some(f.rip), f.rbp);
    crate::panic::stop()
}

fn describe_pf(err: u64) -> &'static str {
    match (err & 1 != 0, err & 2 != 0, err & 16 != 0) {
        (_, _, true) => "instruction fetch",
        (false, false, _) => "read of non-present page",
        (false, true, _) => "write to non-present page",
        (true, false, _) => "read protection violation",
        (true, true, _) => "write protection violation",
    }
}

fn int3_resumes() {
    let before = BREAKPOINTS.load(Ordering::Relaxed);
    // SAFETY: #BP is handled by resuming after the instruction.
    unsafe { core::arch::asm!("int3") };
    // SAFETY: as above.
    unsafe { core::arch::asm!("int3") };
    crate::check_eq!(BREAKPOINTS.load(Ordering::Relaxed), before + 2);
}
crate::ktest!("idt", int3_resumes);

fn descriptor_tables_live() {
    use super::gdt;
    let (cs, ss): (u16, u16);
    let mut tr: u16 = 0;
    // SAFETY: reading segment registers and TR has no side effects.
    unsafe {
        core::arch::asm!("mov {0:x}, cs", "mov {1:x}, ss", "str {2:x}", out(reg) cs, out(reg) ss, inout(reg) tr);
    }
    crate::check_eq!(cs, gdt::KERNEL_CS);
    crate::check_eq!(ss, gdt::KERNEL_DS);
    crate::check_eq!(tr, gdt::TSS_SEL);
    crate::check!(regs::cr0() & regs::CR0_WP != 0);
}
crate::ktest!("idt", descriptor_tables_live);
