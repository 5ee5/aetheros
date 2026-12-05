//! SYSCALL/SYSRET entry.
//!
//! ABI (identical to the reference): number in RAX, arguments in RDI, RSI,
//! RDX, R10, R8; result in RAX. Every register except RAX, RCX and R11 is
//! preserved, as tinylibc's inline asm assumes.

use core::arch::global_asm;

use super::gdt::{KERNEL_CS, USER_CS, USER_DS};
use super::percpu::{OFFSET_KERNEL_RSP, OFFSET_USER_RSP};
use super::regs::{self, IA32_EFER, IA32_FMASK, IA32_LSTAR, IA32_STAR};

/// User registers saved on syscall entry, lowest address first.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SyscallFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r9: u64,
    pub r8: u64,
    pub r10: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rax: u64,
    /// User RFLAGS (from R11).
    pub rflags: u64,
    /// User RIP (from RCX).
    pub rip: u64,
    pub rsp: u64,
}

global_asm!(
    r#"
.section .text.syscall_entry, "ax"
.global syscall_entry
syscall_entry:
    swapgs
    mov gs:[{user_rsp}], rsp
    mov rsp, gs:[{kernel_rsp}]
    // Thread-local copy of the user RSP before anything can preempt us.
    push qword ptr gs:[{user_rsp}]
    push rcx
    push r11
    push rax
    push rdi
    push rsi
    push rdx
    push r10
    push r8
    push r9
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    // GS stays on the kernel base for the whole syscall; interrupts taken
    // meanwhile see CS = kernel and do not swap.
    sti
    // 16 pushes = 128 bytes on a 16-aligned stack top: RSP is aligned here.
    call {dispatch}
    cli
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    pop r9
    pop r8
    pop r10
    pop rdx
    pop rsi
    pop rdi
    pop rax
    pop r11
    pop rcx
    // SYSRET to a non-canonical RCX faults in ring 0 on Intel CPUs; the
    // dispatcher never lets a frame like that through (see `dispatch`).
    pop rsp
    swapgs
    sysretq
"#,
    user_rsp = const OFFSET_USER_RSP,
    kernel_rsp = const OFFSET_KERNEL_RSP,
    dispatch = sym crate::syscall::dispatch,
);

unsafe extern "C" {
    fn syscall_entry();
}

/// Programs this CPU's SYSCALL MSRs.
pub fn init_cpu() {
    // STAR[47:32] = kernel CS (SS = +8). STAR[63:48] = 0x23: SYSRET loads
    // CS = 0x23 + 16 = 0x33 and SS = 0x23 + 8 = 0x2b. The RPL must be in
    // STAR itself: Intel forces RPL 3 on both selectors, but AMD takes SS
    // as is, and with 0x20 user code would run with SS = 0x28 (RPL 0),
    // which the next IRET back to ring 3 rejects with #GP(0x28).
    const SYSRET_BASE: u64 = 0x20 | 3;
    const _: () = assert!(USER_CS == 0x33 && USER_DS == 0x2b && KERNEL_CS == 0x08);
    const _: () =
        assert!((SYSRET_BASE + 16) as u16 == USER_CS && (SYSRET_BASE + 8) as u16 == USER_DS);
    let star = (SYSRET_BASE << 48) | ((KERNEL_CS as u64) << 32);
    // SAFETY: standard SYSCALL configuration; the entry point is ours.
    unsafe {
        regs::wrmsr(IA32_EFER, regs::rdmsr(IA32_EFER) | 1); // SCE
        regs::wrmsr(IA32_STAR, star);
        regs::wrmsr(IA32_LSTAR, syscall_entry as *const () as u64);
        // Clear TF, IF, DF, NT, AC on entry (0x44700, as the reference).
        regs::wrmsr(IA32_FMASK, 0x44700);
    }
}
