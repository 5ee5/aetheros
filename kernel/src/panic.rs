//! Panic handler: report to serial with a frame-pointer backtrace, then stop
//! (or end the QEMU test run with a failure code).

use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::{cpu, qemu};
use crate::console::serial::PanicWriter;

static PANICKING: AtomicBool = AtomicBool::new(false);

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    cpu::disable_interrupts();
    let mut w = PanicWriter;
    if PANICKING.swap(true, Ordering::SeqCst) {
        let _ = writeln!(w, "\nkernel panic: nested panic: {}", info.message());
        cpu::halt_forever();
    }
    let _ = writeln!(w, "\nkernel panic: {}", info.message());
    if let Some(loc) = info.location() {
        let _ = writeln!(w, "  at {}:{}:{}", loc.file(), loc.line(), loc.column());
    }
    backtrace(&mut w, None, cpu::frame_pointer());
    stop()
}

/// Ends a fatal error: under the test harness, exit QEMU with a failure
/// status; otherwise halt this CPU.
pub fn stop() -> ! {
    cpu::disable_interrupts();
    if crate::boot::exit_on_panic() {
        qemu::exit(qemu::ExitCode::Failure);
    }
    cpu::halt_forever()
}

/// Walks the RBP chain (the kernel is built with frame pointers) and prints
/// return addresses. `cargo xtask` symbolizes the `backtrace:` lines.
pub fn backtrace(w: &mut impl Write, first: Option<u64>, mut rbp: u64) {
    let _ = writeln!(w, "backtrace:");
    if let Some(rip) = first {
        let _ = writeln!(w, "  {rip:#018x}");
    }
    for _ in 0..32 {
        // Frames live on kernel stacks: higher half, 8-byte aligned.
        if rbp < 0xffff_8000_0000_0000 || !rbp.is_multiple_of(8) {
            break;
        }
        // SAFETY: best effort on a crashing kernel. Kernel stacks are mapped;
        // the checks above reject the null/garbage terminators we expect.
        let (next, ret) = unsafe { (*(rbp as *const u64), *((rbp + 8) as *const u64)) };
        if ret == 0 {
            break;
        }
        let _ = writeln!(w, "  {ret:#018x}");
        if next <= rbp {
            break;
        }
        rbp = next;
    }
}
