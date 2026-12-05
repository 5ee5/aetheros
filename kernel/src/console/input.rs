//! The console input ring: every keyboard (PS/2, USB HID, serial) pushes
//! bytes here and console reads drain it. Ctrl+C handling hooks in here
//! once processes exist.

use crate::sync::IrqSpinLock;

const SIZE: usize = 256;

struct Ring {
    buf: [u8; SIZE],
    head: usize,
    len: usize,
}

static RING: IrqSpinLock<Ring> = IrqSpinLock::new(Ring { buf: [0; SIZE], head: 0, len: 0 });

/// Appends bytes as one unit (escape sequences stay contiguous). Drops
/// input when full.
pub fn push(bytes: &[u8]) {
    let mut r = RING.lock();
    if r.len + bytes.len() > SIZE {
        return;
    }
    for &b in bytes {
        let tail = (r.head + r.len) % SIZE;
        r.buf[tail] = b;
        r.len += 1;
    }
}

pub fn pop() -> Option<u8> {
    let mut r = RING.lock();
    if r.len == 0 {
        return None;
    }
    let b = r.buf[r.head];
    r.head = (r.head + 1) % SIZE;
    r.len -= 1;
    Some(b)
}

pub fn peek() -> Option<u8> {
    let r = RING.lock();
    (r.len > 0).then(|| r.buf[r.head])
}
