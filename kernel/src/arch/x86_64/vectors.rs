//! Interrupt vector assignments (kept from the reference where they exist).

/// LAPIC timer: scheduler tick.
pub const TIMER: u8 = 0x20;
/// PS/2 keyboard (ISA IRQ1).
pub const KEYBOARD: u8 = 0x21;
/// Voluntary reschedule (`int 0x22`): no EOI, not a tick.
pub const YIELD: u8 = 0x22;
/// COM1 receive (ISA IRQ4).
pub const SERIAL: u8 = 0x24;
/// First vector for dynamically assigned device interrupts.
pub const DEVICE_BASE: u8 = 0x30;
/// TLB shootdown IPI.
pub const TLB_SHOOTDOWN: u8 = 0xfd;
/// Spurious LAPIC interrupt (no EOI).
pub const SPURIOUS: u8 = 0xff;
