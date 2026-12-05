//! Kernel console: COM1 serial (primary, what the smoke tests read) mirrored
//! to the framebuffer text console, plus the `log` backend.
pub mod fb;
pub mod font8x16;
pub mod input;
pub mod logger;
pub mod serial;

use core::fmt::{self, Write};

/// Writes a formatted message to every console as one unit, so output from
/// different CPUs never interleaves mid-line.
pub fn print(args: fmt::Arguments) {
    let mut serial = serial::COM1.lock();
    let _ = serial.write_fmt(args);
    drop(serial);
    fb::write_fmt(args);
}

/// Writes raw bytes (user output) to every console as one unit.
pub fn write_bytes(bytes: &[u8]) {
    let mut serial = serial::COM1.lock();
    for &b in bytes {
        serial.write_byte(b);
    }
    drop(serial);
    fb::write_bytes(bytes);
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => ($crate::console::print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! kprintln {
    () => ($crate::kprint!("\n"));
    ($($arg:tt)*) => ($crate::console::print(format_args!("{}\n", format_args!($($arg)*))));
}
