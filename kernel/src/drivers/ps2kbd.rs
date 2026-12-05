//! PS/2 keyboard on ISA IRQ1, scancode set 1 (the controller's translated
//! default). Produces ASCII, Ctrl+letter control codes, and ANSI escape
//! sequences for the arrow keys (the reference shell's history uses them).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::interrupts::TrapFrame;
use crate::arch::x86_64::port::inb;
use crate::arch::x86_64::{ioapic, irq, lapic, vectors};
use crate::console::input;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;

#[rustfmt::skip]
const PLAIN: [u8; 0x3a] = *b"\0\x1b1234567890-=\x08\tqwertyuiop[]\n\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
#[rustfmt::skip]
const SHIFTED: [u8; 0x3a] = *b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\n\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";

static SHIFT: AtomicBool = AtomicBool::new(false);
static CTRL: AtomicBool = AtomicBool::new(false);
static CAPS: AtomicBool = AtomicBool::new(false);
static EXTENDED: AtomicBool = AtomicBool::new(false);

/// Translates one scancode; returns the bytes to queue, if any.
fn translate(scan: u8, out: &mut [u8; 4]) -> usize {
    if scan == 0xe0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return 0;
    }
    let extended = EXTENDED.swap(false, Ordering::Relaxed);
    let release = scan & 0x80 != 0;
    let code = scan & 0x7f;
    match code {
        0x2a | 0x36 => SHIFT.store(!release, Ordering::Relaxed),
        0x1d => CTRL.store(!release, Ordering::Relaxed),
        0x3a if !release => {
            CAPS.fetch_xor(true, Ordering::Relaxed);
        }
        _ if release => {}
        0x48 | 0x50 | 0x4d | 0x4b if extended => {
            let dir = match code {
                0x48 => b'A',
                0x50 => b'B',
                0x4d => b'C',
                _ => b'D',
            };
            *out = [0x1b, b'[', dir, 0];
            return 3;
        }
        _ if (code as usize) < PLAIN.len() => {
            let shift = SHIFT.load(Ordering::Relaxed);
            let mut c = if shift { SHIFTED[code as usize] } else { PLAIN[code as usize] };
            if c.is_ascii_alphabetic() && CAPS.load(Ordering::Relaxed) {
                c ^= 0x20;
            }
            if CTRL.load(Ordering::Relaxed) && c.is_ascii_alphabetic() {
                c = c.to_ascii_lowercase() - b'a' + 1; // Ctrl+C = 0x03
            }
            if c != 0 {
                out[0] = c;
                return 1;
            }
        }
        _ => {}
    }
    0
}

fn handle(_: &mut TrapFrame) {
    // SAFETY: reading the PS/2 data port acknowledges the byte.
    while unsafe { inb(STATUS) } & 1 != 0 {
        // SAFETY: as above.
        let scan = unsafe { inb(DATA) };
        let mut buf = [0; 4];
        let n = translate(scan, &mut buf);
        if n > 0 {
            input::push(&buf[..n]);
        }
    }
}

pub fn init() {
    // SAFETY: drain stale bytes from the controller.
    while unsafe { inb(STATUS) } & 1 != 0 {
        // SAFETY: as above.
        unsafe { inb(DATA) };
    }
    irq::register(vectors::KEYBOARD, handle);
    ioapic::route_isa(1, vectors::KEYBOARD, lapic::id());
    log::info!("ps2kbd: IRQ1 -> vector {:#x}", vectors::KEYBOARD);
}

fn translation() {
    let mut out = [0u8; 4];
    let mut keys = |scans: &[u8]| -> alloc::vec::Vec<u8> {
        let mut v = alloc::vec::Vec::new();
        for &s in scans {
            let n = translate(s, &mut out);
            v.extend_from_slice(&out[..n]);
        }
        v
    };
    crate::check_eq!(keys(&[0x23, 0xa3, 0x17, 0x97]), b"hi".to_vec());
    crate::check_eq!(keys(&[0x2a, 0x23, 0xa3, 0xaa, 0x17]), b"Hi".to_vec());
    crate::check_eq!(keys(&[0x1d, 0x2e, 0xae, 0x9d]), alloc::vec![3u8]); // Ctrl+C
    crate::check_eq!(keys(&[0xe0, 0x48, 0xe0, 0xc8]), b"\x1b[A".to_vec());
    crate::check_eq!(keys(&[0x1c]), b"\n".to_vec());
}
crate::ktest!("ps2kbd", translation);
