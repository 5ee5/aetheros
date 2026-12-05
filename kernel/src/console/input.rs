//! The console input ring: every keyboard (PS/2, USB HID, serial) pushes
//! bytes here and console reads drain it. Ctrl+C handling hooks in here
//! once processes exist.

use crate::sched::{Interrupted, WaitQueue};
use crate::sync::IrqSpinLock;

const SIZE: usize = 256;

struct Ring {
    buf: [u8; SIZE],
    head: usize,
    len: usize,
}

static RING: IrqSpinLock<Ring> = IrqSpinLock::new(Ring { buf: [0; SIZE], head: 0, len: 0 });
/// Threads blocked in [`wait_byte`].
static READERS: WaitQueue = WaitQueue::new();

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
    drop(r);
    READERS.wake_all();
    if bytes.contains(&0x03) {
        crate::proc::console_interrupt();
    }
}

/// Removes the next byte only if it is `b`.
pub fn pop_if(b: u8) -> bool {
    let mut r = RING.lock();
    if r.len == 0 || r.buf[r.head] != b {
        return false;
    }
    r.head = (r.head + 1) % SIZE;
    r.len -= 1;
    true
}

/// Takes the next byte, sleeping until one arrives. `Err` if the calling
/// thread is killed meanwhile.
pub fn wait_byte() -> Result<u8, Interrupted> {
    loop {
        if let Some(b) = pop() {
            return Ok(b);
        }
        READERS.wait_until_interruptible(|| peek().is_some())?;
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
