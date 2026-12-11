//! PS/2 keyboard on ISA IRQ1, scancode set 1 (the controller's translated
//! default). Produces ASCII, Ctrl+letter control codes, and ANSI escape
//! sequences for the arrow keys (the reference shell's history uses them).
//! Other E0-prefixed keys are ignored rather than read as plain keys.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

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

static SHIFT_L: AtomicBool = AtomicBool::new(false);
static SHIFT_R: AtomicBool = AtomicBool::new(false);
static CTRL_L: AtomicBool = AtomicBool::new(false);
static CTRL_R: AtomicBool = AtomicBool::new(false);
static CAPS: AtomicBool = AtomicBool::new(false);
static EXTENDED: AtomicBool = AtomicBool::new(false);
/// Bytes of a Pause sequence still to drop.
static SKIP: AtomicU8 = AtomicU8::new(0);

/// Translates one scancode; returns the bytes to queue, if any.
fn translate(scan: u8, out: &mut [u8; 4]) -> usize {
    // Pause sends E1 1D 45 E1 9D C5: swallow each E1 and the two bytes after
    // it, which would otherwise read as Ctrl and NumLock.
    if SKIP.load(Ordering::Relaxed) > 0 {
        SKIP.fetch_sub(1, Ordering::Relaxed);
        return 0;
    }
    match scan {
        0xe0 => {
            EXTENDED.store(true, Ordering::Relaxed);
            return 0;
        }
        0xe1 => {
            SKIP.store(2, Ordering::Relaxed);
            return 0;
        }
        _ => {}
    }
    let extended = EXTENDED.swap(false, Ordering::Relaxed);
    let release = scan & 0x80 != 0;
    let code = scan & 0x7f;
    if extended {
        return translate_extended(code, release, out);
    }
    match code {
        0x2a => SHIFT_L.store(!release, Ordering::Relaxed),
        0x36 => SHIFT_R.store(!release, Ordering::Relaxed),
        0x1d => CTRL_L.store(!release, Ordering::Relaxed),
        0x3a if !release => {
            CAPS.fetch_xor(true, Ordering::Relaxed);
        }
        _ if release => {}
        _ if (code as usize) < PLAIN.len() => {
            return emit(PLAIN[code as usize], SHIFTED[code as usize], out);
        }
        _ => {}
    }
    0
}

/// An E0-prefixed key. These share their codes with unrelated plain keys
/// (E0 2E is Volume Down, 2E is C), so only the ones listed here produce
/// anything. Media, Windows and PrintScreen keys are ignored, and so are
/// the fake shifts (E0 2A, E0 36) that some keys send around themselves.
fn translate_extended(code: u8, release: bool, out: &mut [u8; 4]) -> usize {
    match code {
        0x1d => CTRL_R.store(!release, Ordering::Relaxed),
        _ if release => {}
        0x48 | 0x50 | 0x4d | 0x4b => {
            let dir = match code {
                0x48 => b'A',
                0x50 => b'B',
                0x4d => b'C',
                _ => b'D',
            };
            *out = [0x1b, b'[', dir, 0];
            return 3;
        }
        0x1c => return emit(b'\n', b'\n', out), // keypad Enter
        0x35 => return emit(b'/', b'/', out),   // keypad /
        _ => {}
    }
    0
}

/// Applies Shift, Caps Lock and Ctrl to a key and stores the result.
fn emit(plain: u8, shifted: u8, out: &mut [u8; 4]) -> usize {
    let shift = SHIFT_L.load(Ordering::Relaxed) || SHIFT_R.load(Ordering::Relaxed);
    let mut c = if shift { shifted } else { plain };
    if c.is_ascii_alphabetic() && CAPS.load(Ordering::Relaxed) {
        c ^= 0x20;
    }
    if (CTRL_L.load(Ordering::Relaxed) || CTRL_R.load(Ordering::Relaxed)) && c.is_ascii_alphabetic()
    {
        c = c.to_ascii_lowercase() - b'a' + 1; // Ctrl+C = 0x03
    }
    if c == 0 {
        return 0;
    }
    out[0] = c;
    1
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
    // Media keys type nothing; with Ctrl held, Volume Down is not Ctrl+C.
    crate::check_eq!(keys(&[0xe0, 0x20, 0xe0, 0xa0, 0xe0, 0x2e, 0xe0, 0xae]), b"".to_vec());
    crate::check_eq!(keys(&[0x1d, 0xe0, 0x2e, 0xe0, 0xae, 0x9d]), b"".to_vec());
    // PrintScreen (E0 2A E0 37) neither types '*' nor leaves Shift held.
    crate::check_eq!(keys(&[0xe0, 0x2a, 0xe0, 0x37, 0xe0, 0xb7, 0xe0, 0xaa, 0x23]), b"h".to_vec());
    // Right Ctrl works; releasing one Shift keeps the other's effect.
    crate::check_eq!(keys(&[0xe0, 0x1d, 0x2e, 0xae, 0xe0, 0x9d]), alloc::vec![3u8]);
    crate::check_eq!(keys(&[0x2a, 0x36, 0xaa, 0x23, 0xa3, 0xb6]), b"H".to_vec());
    // Keypad Enter and '/', and Pause swallowed whole.
    crate::check_eq!(keys(&[0xe0, 0x1c, 0xe0, 0x35]), b"\n/".to_vec());
    crate::check_eq!(keys(&[0xe1, 0x1d, 0x45, 0xe1, 0x9d, 0xc5, 0x23]), b"h".to_vec());
}
crate::ktest!("ps2kbd", translation);
