//! QEMU `isa-debug-exit` device (port 0xf4): lets tests end the VM with a
//! status. QEMU exits with `(value << 1) | 1`.

use super::port::outl;

const DEBUG_EXIT_PORT: u16 = 0xf4;

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum ExitCode {
    /// Host sees exit status 33.
    Success = 0x10,
    /// Host sees exit status 35.
    Failure = 0x11,
}

pub fn exit(code: ExitCode) -> ! {
    // SAFETY: on real hardware or without the device this port is unused;
    // writing to it is harmless and we halt right after.
    unsafe { outl(DEBUG_EXIT_PORT, code as u32) };
    super::cpu::halt_forever()
}
