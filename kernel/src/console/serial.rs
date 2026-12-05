//! 16550 UART on COM1, 115200 8N1, polled.

use core::fmt;

use crate::arch::x86_64::port::{inb, outb};
use crate::sync::IrqSpinLock;

const COM1_BASE: u16 = 0x3f8;

pub struct SerialPort {
    base: u16,
    ready: bool,
}

pub static COM1: IrqSpinLock<SerialPort> =
    IrqSpinLock::new(SerialPort { base: COM1_BASE, ready: false });

impl SerialPort {
    pub fn init(&mut self) {
        let b = self.base;
        // SAFETY: COM1 is a standard PC port range that we own.
        unsafe {
            outb(b + 1, 0x00); // no UART interrupts
            outb(b + 3, 0x80); // DLAB on
            outb(b, 0x01); // divisor 1 = 115200 baud
            outb(b + 1, 0x00);
            outb(b + 3, 0x03); // 8N1, DLAB off
            outb(b + 2, 0xc7); // FIFO on, cleared, 14-byte threshold
            outb(b + 4, 0x0b); // DTR, RTS, OUT2
        }
        self.ready = true;
    }

    fn line_status(&self) -> u8 {
        // SAFETY: reading LSR has no side effects.
        unsafe { inb(self.base + 5) }
    }

    pub fn write_byte(&mut self, byte: u8) {
        if !self.ready {
            return;
        }
        if byte == b'\n' {
            self.raw_put(b'\r');
        }
        self.raw_put(byte);
    }

    fn raw_put(&mut self, byte: u8) {
        while self.line_status() & 0x20 == 0 {
            core::hint::spin_loop();
        }
        // SAFETY: THR write on our port.
        unsafe { outb(self.base, byte) };
    }

    /// Returns a received byte, if any.
    pub fn try_read(&mut self) -> Option<u8> {
        if self.ready && self.line_status() & 1 != 0 {
            // SAFETY: RBR read on our port; consumes the byte.
            Some(unsafe { inb(self.base) })
        } else {
            None
        }
    }
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.bytes().for_each(|b| self.write_byte(b));
        Ok(())
    }
}

pub fn init() {
    COM1.lock().init();
}

/// Switches COM1 input to interrupts (ISA IRQ4): received bytes go to the
/// console input ring.
pub fn enable_rx_interrupt() {
    use crate::arch::x86_64::{ioapic, irq, lapic, vectors};
    irq::register(vectors::SERIAL, |_| {
        let mut port = COM1.lock();
        let mut buf = [0u8; 16];
        let mut n = 0;
        while let Some(b) = port.try_read() {
            buf[n] = b;
            n += 1;
            if n == buf.len() {
                super::input::push(&buf);
                n = 0;
            }
        }
        drop(port);
        super::input::push(&buf[..n]);
    });
    ioapic::route_isa(4, vectors::SERIAL, lapic::id());
    // SAFETY: IER bit 0 = "received data available" interrupt.
    unsafe { outb(COM1_BASE + 1, 0x01) };
}

/// Lock-free writer for the panic path: if the panicking CPU (or a dead one)
/// holds the lock we must still get the message out.
pub struct PanicWriter;

impl fmt::Write for PanicWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut port = SerialPort { base: COM1_BASE, ready: true };
        s.bytes().for_each(|b| port.write_byte(b));
        Ok(())
    }
}
